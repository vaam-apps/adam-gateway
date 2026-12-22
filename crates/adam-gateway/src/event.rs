//! The gateway's one internal answer stream (ADR-0058, amended 2026-12-02): whatever a provider adapter
//! speaks upstream (Responses over SSE, Responses over a WebSocket, later Chat Completions and Anthropic
//! Messages), it hands the rest of the gateway the same [`Chunk`]s. A front door (the Responses SSE answer,
//! the compact stream, later Chat Completions and Messages) and the usage tap read [`Event`]s and never a
//! provider's own framing. Translation happens at the edges of the gateway, never between two provider wires.
//!
//! A [`Chunk`] also carries `raw`: the bytes a Responses SSE front door writes as the provider wrote them (an
//! SSE adapter passes its network chunk on untouched; a WebSocket adapter renders one SSE event per frame).
//! `raw` is only meaningful when the provider's wire is the front door's wire.

use std::borrow::Cow;

use bytes::Bytes;

use crate::tokens::{ResponseMeta, Usage};

/// How an answer that did not fail ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// The model finished (`response.completed`).
    Completed,
    /// It ran out of output tokens (`response.incomplete`, `max_output_tokens`).
    Length,
    /// It stopped for another reason (`response.incomplete`).
    Incomplete,
}

/// One thing an answer said. No variant keeps more than the front doors need.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// The answer began (`response.created`, `response.in_progress`).
    Created {
        /// The provider's id, cut to 256 characters.
        id: Option<String>,
        /// Unix seconds, when the provider said.
        created: Option<u64>,
        /// What the event says about itself.
        meta: ResponseMeta,
    },
    /// A piece of the answer's text.
    Text(String),
    /// A piece of the model's reasoning: its text (`response.reasoning_text.delta`, llama.cpp) or its summary.
    Reasoning(String),
    /// A whole tool call.
    ToolCall {
        /// The call's id.
        call_id: String,
        /// The function's name.
        name: String,
        /// The arguments, as the model wrote them.
        arguments: String,
    },
    /// The answer ended, with its usage.
    Done {
        /// How it ended.
        ending: Ending,
        /// Usage and identifying fields.
        meta: ResponseMeta,
    },
    /// The provider failed the call (`response.failed`, `error`).
    Failed {
        /// What the event says about itself.
        meta: ResponseMeta,
    },
    /// What the provider has counted so far, when it counts before the end (Anthropic's `message_start` and
    /// `message_delta`, Gemini's `usageMetadata` on every chunk). Cumulative: the last one wins. It is metered
    /// only when the **caller** leaves before the answer ends (ADR-0058, decision 6); a cut or failed answer
    /// stays unmetered, and a finished one is metered from its `Done`.
    Progress {
        /// The counts so far.
        usage: Usage,
    },
    /// Bytes of content that the provider produced and the gateway holds back instead of sending on as they come (the arguments of a
    /// tool call, which are sent whole when the call is complete). Nothing renders it; a call on a person's own key counts it, because
    /// the provider has produced it whether or not the call lives to send it.
    Held {
        /// How many bytes came.
        bytes: u64,
    },
    /// An event that has the right shape for its kind but cannot be used (a tool call without its fields).
    Malformed,
    /// Nothing the gateway reads. It is still in `raw`.
    Other,
}

impl Event {
    /// Whether nothing follows this event on a call.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Done { .. } | Self::Failed { .. })
    }
}

impl Event {
    /// Whether the event is for the gateway's own counting and nothing else: no front door, and no byte on the wire, is made from it.
    #[must_use]
    pub fn is_internal(&self) -> bool {
        matches!(self, Self::Held { .. })
    }
}

/// What an adapter hands on at once: the provider's bytes, and the events they hold.
#[derive(Clone, Debug)]
pub struct Chunk {
    /// A Responses SSE rendering of `events`, or the network chunk itself.
    pub raw: Bytes,
    /// The events this chunk completes (it may complete none).
    pub events: Vec<Event>,
}

impl Chunk {
    /// Whether the chunk has nothing for a caller: no bytes, and only internal events. It is read by the counters and goes no
    /// further (a front door, the billing-id stamper and the wire never see it, and it is never the end of a stream).
    #[must_use]
    pub fn is_internal_only(&self) -> bool {
        self.raw.is_empty() && !self.events.is_empty() && self.events.iter().all(Event::is_internal)
    }
}

/// Reads one provider wire's SSE `data:` payloads into [`Event`]s. Each adapter has one; the gateway's
/// translation of a streamed answer (`provider_chat.rs`) is generic over it.
pub trait WireDecoder: Send {
    /// One SSE `data:` payload.
    fn feed(&mut self, data: &[u8]) -> Vec<Event>;
    /// The bytes ended: what an answer that finished without its closing marker still owes.
    fn finish(&mut self) -> Vec<Event>;
    /// Whether the answer ended (a `Done` or a `Failed` was produced).
    fn is_done(&self) -> bool;
}

/// The two fields a text delta is read by. Other fields are skipped without being built.
#[derive(serde::Deserialize)]
struct Hot<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow, default)]
    delta: Option<Cow<'a, str>>,
}

#[derive(serde::Deserialize)]
struct Kind<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
}

/// The `type` of a Responses event, when it has one.
#[must_use]
pub fn kind_of(data: &[u8]) -> Option<String> {
    serde_json::from_slice::<Kind<'_>>(data)
        .ok()
        .map(|k| k.kind.into_owned())
}

fn meta_of(value: &serde_json::Value) -> ResponseMeta {
    let mut meta = ResponseMeta::default();
    meta.absorb(value);
    meta
}

/// Read one Responses event (the JSON of an SSE `data:` or of a WebSocket text frame).
#[must_use]
pub fn decode_responses(data: &[u8]) -> Event {
    use serde_json::Value;
    // The hot path: a text delta is most of an answer's events. Read only its two fields, with no tree.
    // Anything that does not fit falls through to the full read below.
    if let Ok(Hot {
        kind,
        delta: Some(delta),
    }) = serde_json::from_slice::<Hot<'_>>(data)
    {
        match &*kind {
            "response.output_text.delta" => return Event::Text(delta.into_owned()),
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                return Event::Reasoning(delta.into_owned());
            }
            _ => {}
        }
    }
    let Ok(event) = serde_json::from_slice::<Value>(data) else {
        // Not JSON (`[DONE]`, a comment): not a Responses event.
        return Event::Other;
    };
    let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "response.created" | "response.in_progress" => {
            let response = event.get("response");
            Event::Created {
                id: response
                    .and_then(|r| r.get("id"))
                    .and_then(Value::as_str)
                    .map(|id| id.chars().take(256).collect()),
                created: response
                    .and_then(|r| r.get("created_at"))
                    .and_then(Value::as_u64),
                meta: meta_of(&event),
            }
        }
        "response.output_text.delta"
        | "response.reasoning_text.delta"
        | "response.reasoning_summary_text.delta" => {
            let Some(delta) = event.get("delta").and_then(Value::as_str) else {
                return Event::Other;
            };
            if kind == "response.output_text.delta" {
                Event::Text(delta.to_owned())
            } else {
                Event::Reasoning(delta.to_owned())
            }
        }
        "response.output_item.done" => {
            let Some(item) = event.get("item") else {
                return Event::Other;
            };
            if item.get("type").and_then(Value::as_str) != Some("function_call") {
                return Event::Other;
            }
            let field = |k: &str| item.get(k).and_then(Value::as_str).map(str::to_owned);
            match (field("call_id"), field("name"), field("arguments")) {
                (Some(call_id), Some(name), Some(arguments)) => Event::ToolCall {
                    call_id,
                    name,
                    arguments,
                },
                _ => Event::Malformed,
            }
        }
        "response.completed" | "response.incomplete" => {
            let response = event.get("response").unwrap_or(&Value::Null);
            let ending = if kind == "response.completed" {
                Ending::Completed
            } else if response
                .get("incomplete_details")
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str)
                == Some("max_output_tokens")
            {
                Ending::Length
            } else {
                Ending::Incomplete
            };
            Event::Done {
                ending,
                meta: meta_of(&event),
            }
        }
        "response.failed" | "error" => Event::Failed {
            meta: meta_of(&event),
        },
        _ => {
            // Other events (`response.output_item.added`, ...) may still carry a `usage` object.
            let meta = meta_of(&event);
            if meta.usage.is_some() {
                Event::Created {
                    id: None,
                    created: None,
                    meta,
                }
            } else {
                Event::Other
            }
        }
    }
}

/// Folds a stream's events into what the usage record and the metrics need. Holds one `ResponseMeta`.
#[derive(Debug, Default)]
pub struct UsageTap {
    meta: ResponseMeta,
    progress: Option<Usage>,
    ended: bool,
}

impl UsageTap {
    /// A tap that has seen nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Show the tap the events of a chunk.
    pub fn feed(&mut self, events: &[Event]) {
        for event in events {
            match event {
                Event::Created { meta, .. } => self.meta.merge(meta),
                Event::Done { meta, .. } | Event::Failed { meta } => {
                    self.ended = true;
                    self.meta.merge(meta);
                }
                Event::Progress { usage } => self.progress = Some(*usage),
                _ => {}
            }
        }
    }

    /// What was seen.
    pub fn finish(&mut self) -> ResponseMeta {
        std::mem::take(&mut self.meta)
    }

    /// What was seen when the caller left before the answer ended: the last counts the provider gave, if
    /// the answer's own end (a `Done` or a `Failed`) never came. The provider bills what it generated.
    pub fn finish_caller_left(&mut self) -> ResponseMeta {
        let mut meta = std::mem::take(&mut self.meta);
        if !self.ended && meta.usage.is_none() {
            meta.usage = self.progress;
        }
        meta
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_delta_is_text_and_a_summary_delta_is_reasoning() {
        assert_eq!(
            decode_responses(br#"{"type":"response.output_text.delta","delta":"hi"}"#),
            Event::Text("hi".into())
        );
        assert_eq!(
            decode_responses(br#"{"type":"response.reasoning_summary_text.delta","delta":"hm"}"#),
            Event::Reasoning("hm".into())
        );
    }

    #[test]
    fn the_end_carries_usage_and_the_tap_finds_it() {
        let mut tap = UsageTap::new();
        tap.feed(&[
            decode_responses(
                br#"{"type":"response.created","response":{"id":"r0","model":"m","created_at":5}}"#,
            ),
            decode_responses(
                br#"{"type":"response.completed","response":{"id":"r0","status":"completed","usage":{"input_tokens":7,"output_tokens":3}}}"#,
            ),
        ]);
        let meta = tap.finish();
        let usage = meta.usage.expect("usage");
        assert_eq!(
            (usage.input_tokens, usage.output_tokens, usage.total_tokens),
            (7, 3, 10)
        );
        assert_eq!(meta.finish_reasons, ["stop"]);
        assert_eq!(meta.model.as_deref(), Some("m"));
    }

    #[test]
    fn counts_before_the_end_are_metered_only_when_the_caller_left() {
        let usage = Usage {
            unreadable: false,
            input_tokens: 10,
            output_tokens: 2,
            total_tokens: 12,
            cached_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: None,
        };
        let mut tap = UsageTap::new();
        tap.feed(&[Event::Progress { usage }]);
        assert_eq!(tap.finish().usage, None, "a cut answer is not metered");
        let mut tap = UsageTap::new();
        tap.feed(&[Event::Progress { usage }]);
        assert_eq!(tap.finish_caller_left().usage, Some(usage));
        // An answer that ended is metered from its own end, never from the progress.
        let mut tap = UsageTap::new();
        tap.feed(&[
            Event::Progress { usage },
            Event::Failed {
                meta: ResponseMeta::default(),
            },
        ]);
        assert_eq!(tap.finish_caller_left().usage, None);
    }

    #[test]
    fn an_incomplete_answer_by_length_and_a_tool_call_without_its_fields() {
        assert!(matches!(
            decode_responses(
                br#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#
            ),
            Event::Done {
                ending: Ending::Length,
                ..
            }
        ));
        assert_eq!(
            decode_responses(
                br#"{"type":"response.output_item.done","item":{"type":"function_call","name":"f"}}"#
            ),
            Event::Malformed
        );
        assert_eq!(decode_responses(b"[DONE]"), Event::Other);
    }
}

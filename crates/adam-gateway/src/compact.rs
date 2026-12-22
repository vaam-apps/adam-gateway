//! The compact answer stream (ADR-0058, "The compact stream for Another's apps"): the provider's events
//! (the gateway's own `Event`s, whatever the provider's wire and transport) in, the items of `application/cbor-seq` out, under the flush rule (the first token at once, then
//! at least every 50 ms; `adam-llm-stream` holds the rule and the codec, this module holds the clock).
//!
//! State lives only within one stream: two batchers, a few counters and the open item. Nothing outlives it.
//! Nothing here is logged: not a delta, not a reasoning summary, not a tool call.

use std::io;
use std::pin::Pin;
use std::time::Duration;

use adam_llm_stream::{Batcher, ErrorClass, Flushed, Item, KEEP_ALIVE_AFTER, Stop, encode};
use async_stream::stream;
use bytes::Bytes;
use futures_util::{Stream, StreamExt as _};
use tokio::time::{Instant, sleep_until};

use crate::event::{Chunk, Ending, Event};
use crate::provider::ProviderError;
use crate::telemetry::{StreamGuard, Telemetry};

/// A tool call larger than this ends the stream with a gateway error (ADR-0058).
const MAX_TOOL_CALL: usize = 1 << 20;

fn message(class: ErrorClass) -> &'static str {
    match class {
        ErrorClass::Provider => "The provider failed the call.",
        ErrorClass::Silent => "The provider stopped answering.",
        ErrorClass::Closed => "The provider closed the answer early.",
        ErrorClass::Gateway => "The gateway could not read the provider's answer.",
    }
}

/// What one answer needs to become items.
struct Converter {
    model: String,
    telemetry: Telemetry,
    text: Batcher,
    reasoning: Batcher,
    header_sent: bool,
    tool_calls: bool,
    closed: bool,
    id: String,
    created: Option<u64>,
}

impl Converter {
    fn new(model: String, telemetry: Telemetry) -> Self {
        Self {
            model,
            telemetry,
            text: Batcher::new(),
            reasoning: Batcher::new(),
            header_sent: false,
            tool_calls: false,
            closed: false,
            id: String::new(),
            created: None,
        }
    }

    fn emit(&self, item: &Item, out: &mut Vec<u8>) {
        encode(item, out);
    }

    /// Write a flushed batch and record how late it was.
    fn write(&self, batch: &Flushed, now: Duration, reasoning: bool, out: &mut Vec<u8>) {
        self.telemetry
            .flush(batch.lateness(now), batch.is_late(now));
        let text = batch.text.clone();
        self.emit(
            &if reasoning {
                Item::Reasoning(text)
            } else {
                Item::Text(text)
            },
            out,
        );
    }

    /// Everything open goes out, in the order it opened, before another kind of item.
    fn flush_all(&mut self, now: Duration, out: &mut Vec<u8>) {
        let mut open: Vec<(Flushed, bool)> = [
            (self.reasoning.flush(now), true),
            (self.text.flush(now), false),
        ]
        .into_iter()
        .filter_map(|(f, r)| f.map(|f| (f, r)))
        .collect();
        open.sort_by_key(|(f, _)| f.opened);
        for (batch, reasoning) in open {
            self.write(&batch, now, reasoning, out);
        }
    }

    fn header(&mut self, out: &mut Vec<u8>) {
        if !self.header_sent {
            self.header_sent = true;
            let item = Item::Header {
                id: self.id.clone(),
                model: self.model.clone(),
                created: self.created,
            };
            self.emit(&item, out);
        }
    }

    fn fail(&mut self, class: ErrorClass, now: Duration, out: &mut Vec<u8>) {
        if self.closed {
            return;
        }
        self.header(out);
        self.flush_all(now, out);
        self.emit(
            &Item::Error {
                class,
                retryable: class.retryable(),
                message: message(class).to_owned(),
            },
            out,
        );
        self.closed = true;
    }

    /// A piece of text (or of the reasoning summary): the other kind's open batch goes first, then this one's.
    fn on_delta(&mut self, delta: &str, reasoning: bool, now: Duration, out: &mut Vec<u8>) {
        self.header(out);
        // Order is exact: the other kind's open batch goes first.
        let other = if reasoning {
            self.text.flush(now)
        } else {
            self.reasoning.flush(now)
        };
        if let Some(batch) = other {
            self.write(&batch, now, !reasoning, out);
        }
        let batcher = if reasoning {
            &mut self.reasoning
        } else {
            &mut self.text
        };
        if let Some(batch) = batcher.push(now, delta) {
            self.write(&batch, now, reasoning, out);
        }
    }

    fn on_event(&mut self, event: Event, now: Duration, out: &mut Vec<u8>) {
        if self.closed {
            return;
        }
        match event {
            Event::Created { id, created, .. } => {
                if let Some(id) = id {
                    self.id = id;
                }
                self.created = created;
                self.header(out);
            }
            Event::Text(delta) => self.on_delta(&delta, false, now, out),
            Event::Reasoning(delta) => self.on_delta(&delta, true, now, out),
            Event::ToolCall {
                call_id,
                name,
                arguments,
            } => {
                if arguments.len() > MAX_TOOL_CALL {
                    return self.fail(ErrorClass::Gateway, now, out);
                }
                self.header(out);
                self.flush_all(now, out);
                self.tool_calls = true;
                self.emit(
                    &Item::ToolCall {
                        call_id,
                        name,
                        arguments,
                    },
                    out,
                );
            }
            Event::Malformed => self.fail(ErrorClass::Gateway, now, out),
            Event::Done { ending, meta } => {
                let usage = meta.usage.unwrap_or_default();
                let stop = match ending {
                    Ending::Completed if self.tool_calls => Stop::ToolCalls,
                    Ending::Completed => Stop::Stop,
                    Ending::Length => Stop::Length,
                    Ending::Incomplete => Stop::Other,
                };
                self.header(out);
                self.flush_all(now, out);
                self.emit(
                    &Item::Trailer {
                        stop,
                        input_tokens: usage.input_tokens,
                        output_tokens: usage.output_tokens,
                        cached_input_tokens: Some(usage.cached_tokens),
                        reasoning_output_tokens: usage.reasoning_tokens,
                    },
                    out,
                );
                self.closed = true;
            }
            Event::Failed { .. } => self.fail(ErrorClass::Provider, now, out),
            Event::Other | Event::Progress { .. } | Event::Held { .. } => {}
        }
    }

    /// A timer fired: flush what is due.
    fn on_tick(&mut self, now: Duration, out: &mut Vec<u8>) {
        for (batch, reasoning) in [
            (self.reasoning.poll(now), true),
            (self.text.poll(now), false),
        ] {
            if let Some(batch) = batch {
                self.write(&batch, now, reasoning, out);
            }
        }
    }

    fn deadline(&self) -> Option<Duration> {
        [self.text.deadline(), self.reasoning.deadline()]
            .into_iter()
            .flatten()
            .min()
    }
}

/// The provider's events as the body of a compact answer. Each item is encoded whole; a flush is one
/// `Bytes`, so one write. The stream counts in `llm_streams_active` for as long as it exists.
pub fn compact<S>(
    upstream: S,
    model: String,
    telemetry: Telemetry,
) -> Pin<Box<dyn Stream<Item = Result<Bytes, io::Error>> + Send>>
where
    S: Stream<Item = Result<Chunk, ProviderError>> + Send + Unpin + 'static,
{
    let mut upstream = upstream;
    Box::pin(stream! {
        let _active: StreamGuard = telemetry.stream_started();
        let start = Instant::now();
        let mut conv = Converter::new(model, telemetry);
        let mut last_write = start;
        let mut ended = false;
        while !ended {
            let keep_alive = last_write + KEEP_ALIVE_AFTER;
            let wake = conv
                .deadline()
                .map_or(keep_alive, |d| (start + d).min(keep_alive));
            let mut out = Vec::new();
            tokio::select! {
                chunk = upstream.next() => {
                    let now = start.elapsed();
                    match chunk {
                        Some(Ok(chunk)) => {
                            for event in chunk.events {
                                conv.on_event(event, now, &mut out);
                            }
                        }
                        Some(Err(error)) => {
                            let class = if error == ProviderError::Timeout {
                                ErrorClass::Silent
                            } else {
                                ErrorClass::Closed
                            };
                            conv.fail(class, now, &mut out);
                            ended = true;
                        }
                        None => {
                            // A stream that ends with neither a trailer nor an error was cut.
                            conv.fail(ErrorClass::Closed, now, &mut out);
                            ended = true;
                        }
                    }
                }
                () = sleep_until(wake), if !conv.closed => {
                    let now = start.elapsed();
                    conv.on_tick(now, &mut out);
                    if out.is_empty() && !conv.closed && Instant::now() >= keep_alive {
                        encode(&Item::KeepAlive, &mut out);
                    }
                }
            }
            if !out.is_empty() {
                last_write = Instant::now();
                yield Ok(Bytes::from(out));
            }
        }
    })
}

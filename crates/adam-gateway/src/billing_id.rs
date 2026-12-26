//! The `billing_id` of a call: the id the gateway debits it under, told to the caller so it can look up what the ledger billed
//! (the owner's decision of 2026-12-06).
//!
//! * **Its value** is exactly the call's `event_id`, minted by [`new_billing_id`] (a UUID v7 in Crockford base32, 26 characters). The debit's meters are `<event_id>:<meter>`, so the ledger's events for the
//!   call are `<billing_id>:<meter>` ([`crate::debit`]). Nothing of the debit, the outbox or the reconciler changes.
//! * **Where.** In the `usage` of each front door's final answer: the Responses object (and its last event, `response.completed`,
//!   `response.incomplete` or `response.failed`, because a header would go out before the answer ends), the Chat Completions
//!   `usage` and the Messages `usage` of the last `message_delta`. A stored response keeps it, so a later read gives the same value.
//! * **When.** Only a call that is metered *and* debited has it: a 2xx answer whose usage counts at least one token, on a gateway
//!   whose usage sink debits ([`crate::usage::UsageSink::debits`]). Any other call has no `billing_id`: the field is **left out**,
//!   never `null`, as the usage's other optional fields are (`reasoning_tokens` and `cache_write_tokens` are left out when unknown).
//!
//! The id is set here and nowhere else; a `billing_id` a provider sent is never read.

use bytes::Bytes;
use serde_json::Value;

use crate::event::Event;
use crate::tokens::Usage;

/// The id of a new call: its `event_id` and its `billing_id`.
///
/// A UUID v7 (a 48-bit Unix time in milliseconds, then random bits) written as a ULID: its 16 bytes, big-endian, in 26 Crockford
/// base32 characters. It is shorter than the 36 characters of a UUID's text, and it sorts as text in the order of the time it was
/// minted, which helps the ledger's `(event_id, occurred_on)` index (the owner's decision of 2026-12-07).
///
/// Nothing reads the format back: the outbox, the reconciler and the ledger take an id as a printable string of at most 128
/// bytes, so the 36-character UUID v4 ids of earlier calls, in the outbox and in the archive, are still accepted.
#[must_use]
pub fn new_billing_id() -> String {
    encode(uuid::Uuid::now_v7().as_bytes())
}

/// `bytes`, big-endian, in 26 Crockford base32 characters: 128 bits padded with two zero bits in front to 130, as a ULID is.
fn encode(bytes: &[u8; 16]) -> String {
    const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut n = u128::from_be_bytes(*bytes);
    let mut out = [0_u8; 26];
    for slot in out.iter_mut().rev() {
        *slot = ALPHABET[(n & 31) as usize];
        n >>= 5;
    }
    out.iter().map(|&b| char::from(b)).collect()
}

/// The field's name, in every `usage`.
pub(crate) const FIELD: &str = "billing_id";

/// The terminal Responses events whose `response.usage` is stamped.
const TERMINAL: [&[u8]; 3] = [
    b"response.completed",
    b"response.incomplete",
    b"response.failed",
];

/// Whether a call with this usage has a debit: the debit sends a meter for each count above zero, and no batch when there is
/// none ([`crate::debit::Batch::of`]).
pub(crate) fn bills(usage: &Usage) -> bool {
    usage.input_tokens > 0 || usage.output_tokens > 0 || usage.cached_tokens > 0
}

/// Put `id` in a `usage` object, when there is one to put.
pub(crate) fn insert(usage: &mut Value, id: Option<&str>) {
    if let (Some(id), Value::Object(usage)) = (id, usage) {
        usage.insert(FIELD.to_owned(), Value::String(id.to_owned()));
    }
}

/// Mark the terminal events of a chunk that carry billable usage with `id`.
pub(crate) fn tag(events: &mut [Event], id: &str) {
    for event in events {
        if let Event::Done { meta, .. } | Event::Failed { meta } = event
            && meta.usage.as_ref().is_some_and(bills)
        {
            meta.billing_id = Some(id.to_owned());
        }
    }
}

/// A whole Responses body with `id` in its `usage`. A body that is not a JSON object with a `usage` object is returned as it is.
pub(crate) fn stamp_body(body: Bytes, id: &str) -> Bytes {
    let Ok(mut value) = serde_json::from_slice::<Value>(&body) else {
        return body;
    };
    let Some(usage @ Value::Object(_)) = value.get_mut("usage") else {
        return body;
    };
    insert(usage, Some(id));
    match serde_json::to_vec(&value) {
        Ok(stamped) => Bytes::from(stamped),
        Err(_) => body,
    }
}

/// The most bytes of an event that is not complete the stamper holds. A stream with no blank line to end an event in this many
/// bytes is passed on as it is.
const MAX_HELD: usize = 4 << 20;

/// Writes `billing_id` into the terminal event of a Responses SSE stream, from the bytes the gateway forwards.
///
/// The provider's bytes come in network chunks that can cut an event anywhere, so the stamper passes on **whole events**: the part
/// of an event that is not complete waits for the rest of it (a blank line ends an event, as [`crate::sse::SseReader`] reads it).
/// A provider writes an event whole, so the wait is the end of one write. Events with no `usage` pass on byte for byte.
#[derive(Debug)]
pub(crate) struct Stamper {
    id: String,
    /// Bytes after the last blank line.
    held: Vec<u8>,
    /// Where the line being read starts in `held`.
    line: usize,
}

impl Stamper {
    pub(crate) fn new(id: String) -> Self {
        Self {
            id,
            held: Vec::new(),
            line: 0,
        }
    }

    /// The bytes to pass on for the chunk `raw`: the events it completes, those the stamper held included. With `terminal`, an
    /// event of the chunk is the answer's end, and is stamped. With `end`, nothing more follows: everything held goes.
    pub(crate) fn push(&mut self, raw: &[u8], terminal: bool, end: bool) -> Bytes {
        self.held.extend_from_slice(raw);
        let cut = if end || self.held.len() > MAX_HELD {
            self.line = 0;
            self.held.len()
        } else {
            let cut = self.boundary();
            self.line -= cut;
            cut
        };
        let ready: Vec<u8> = self.held.drain(..cut).collect();
        if terminal && !ready.is_empty() {
            stamp_events(&ready, &self.id)
        } else {
            Bytes::from(ready)
        }
    }

    /// What is left when the stream ends.
    pub(crate) fn finish(&mut self) -> Option<Bytes> {
        self.line = 0;
        (!self.held.is_empty()).then(|| Bytes::from(std::mem::take(&mut self.held)))
    }

    /// The end of the last whole event in `held` (0 when none), reading only what is new.
    fn boundary(&mut self) -> usize {
        let mut last = 0;
        let mut start = self.line;
        while let Some(at) = self.held[start..].iter().position(|&b| b == b'\n') {
            let end = start + at;
            if is_blank(&self.held[start..end]) {
                last = end + 1;
            }
            start = end + 1;
        }
        self.line = start;
        last
    }
}

/// A line (without its `\n`) that ends an event.
fn is_blank(line: &[u8]) -> bool {
    line.is_empty() || line == b"\r"
}

/// `events` (whole events) with every terminal one stamped.
fn stamp_events(events: &[u8], id: &str) -> Bytes {
    let mut out = Vec::with_capacity(events.len() + 64);
    let mut block = 0;
    let mut at = 0;
    for line in events.split_inclusive(|&b| b == b'\n') {
        at += line.len();
        if is_blank(line.strip_suffix(b"\n").unwrap_or(line)) {
            stamp_block(&events[block..at], id, &mut out);
            block = at;
        }
    }
    if block < events.len() {
        stamp_block(&events[block..], id, &mut out);
    }
    Bytes::from(out)
}

/// One event's bytes, written to `out` with its `usage` stamped when it is a terminal event that carries billable usage.
fn stamp_block(block: &[u8], id: &str, out: &mut Vec<u8>) {
    match stamped(block, id) {
        Some(stamped) => out.extend_from_slice(&stamped),
        None => out.extend_from_slice(block),
    }
}

fn stamped(block: &[u8], id: &str) -> Option<Vec<u8>> {
    if !TERMINAL
        .iter()
        .any(|name| block.windows(name.len()).any(|w| w == *name))
    {
        return None;
    }
    let mut data = Vec::new();
    let mut found = false;
    let mut crlf = false;
    for line in block.split_inclusive(|&b| b == b'\n') {
        if let Some(rest) = data_of(line) {
            if found {
                data.push(b'\n');
            } else {
                crlf = line.ends_with(b"\r\n");
            }
            data.extend_from_slice(rest);
            found = true;
        }
    }
    if !found {
        return None;
    }
    let mut event: Value = serde_json::from_slice(&data).ok()?;
    if !matches!(
        event.get("type").and_then(Value::as_str),
        Some("response.completed" | "response.incomplete" | "response.failed")
    ) {
        return None;
    }
    let billable = event
        .get("response")
        .and_then(|r| r.get("usage"))
        .filter(|u| u.is_object())
        .and_then(Usage::from_openai)
        .is_some_and(|u| bills(&u));
    if !billable {
        return None;
    }
    insert(event.get_mut("response")?.get_mut("usage")?, Some(id));
    let json = serde_json::to_vec(&event).ok()?;
    let mut out = Vec::with_capacity(block.len() + 64);
    let mut written = false;
    for line in block.split_inclusive(|&b| b == b'\n') {
        if data_of(line).is_none() {
            out.extend_from_slice(line);
        } else if !written {
            // The event's `data:` lines were one JSON value: it goes back as one line, where the first was.
            out.extend_from_slice(b"data: ");
            out.extend_from_slice(&json);
            out.extend_from_slice(if crlf { b"\r\n" } else { b"\n" });
            written = true;
        }
    }
    Some(out)
}

/// The payload of a `data:` line, without its field name, one optional space or its line end.
fn data_of(line: &[u8]) -> Option<&[u8]> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let rest = line.strip_prefix(b"data:")?;
    Some(rest.strip_prefix(b" ").unwrap_or(rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debit::Batch;
    use crate::usage::UsageEvent;
    use serde_json::json;

    const ID: &str = "4c0f6c1e-0000-4000-8000-000000000001";

    const ALPHABET: &str = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";

    #[test]
    fn a_new_id_is_26_characters_of_the_crockford_alphabet_and_starts_with_0_to_7() {
        for _ in 0..1000 {
            let id = new_billing_id();
            assert_eq!(id.len(), 26, "{id}");
            assert!(id.chars().all(|c| ALPHABET.contains(c)), "{id}");
            assert!(matches!(id.as_bytes()[0], b'0'..=b'7'), "{id}");
        }
    }

    #[test]
    fn ids_minted_two_milliseconds_apart_sort_in_time_order_as_strings() {
        let mut ids = Vec::new();
        for _ in 0..5 {
            ids.push(new_billing_id());
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted);
        sorted.dedup();
        assert_eq!(sorted.len(), ids.len());
    }

    #[test]
    fn an_id_is_a_uuid_v7_of_the_time_it_was_minted() {
        let before = chrono::Utc::now().timestamp_millis();
        let id = new_billing_id();
        let after = chrono::Utc::now().timestamp_millis();
        // The first 10 characters are the 48-bit time (and the two padding bits), 5 bits each.
        let time = id[..10].bytes().fold(0_i64, |n, c| {
            n << 5 | ALPHABET.find(c as char).unwrap() as i64
        });
        assert!((before..=after).contains(&time), "{before} {time} {after}");
    }

    #[test]
    fn a_fixed_uuid_encodes_to_its_known_ulid_text() {
        // The UUID v7 of RFC 9562, appendix A.6. Its 128 bits, written as 2 padding bits and 26 groups of 5:
        //   00 00000 00001 01111 11100 10001 01110 00100 11110 01101 10000 01111 10011 00001
        //      11001 10001 10001 00110 11100 00001 10000 00110 00000 01110 01110 01100 01111
        // that is the digits 0 1 15 28 17 14 4 30 13 16 15 19 1 25 17 17 6 28 1 16 6 0 14 14 12 15 of the alphabet, which are
        //   0 1 F W H E 4 Y D G F K 1 S H H 6 W 1 G 6 0 E E C F
        // (The first ten characters are the time, 0x017F22E279B0 = 1645557742000 ms, 2022-02-22T19:22:22Z.)
        let uuid = uuid::Uuid::parse_str("017f22e2-79b0-7cc3-98c4-dc0c0c07398f").unwrap();
        assert_eq!(encode(uuid.as_bytes()), "01FWHE4YDGFK1SHH6W1G60EECF");
        assert_eq!(encode(&[0; 16]), "0".repeat(26));
        assert_eq!(encode(&[0xff; 16]), format!("7{}", "Z".repeat(25)));
    }

    fn done(usage: Value) -> String {
        format!(
            "event: response.completed\ndata: {}\n\n",
            json!({"type": "response.completed", "response": {"id": "r1", "usage": usage}})
        )
    }

    fn usage_of(bytes: &[u8]) -> Value {
        let text = std::str::from_utf8(bytes).expect("utf-8");
        let data = text
            .lines()
            .find_map(|l| l.strip_prefix("data: "))
            .expect("a data line");
        serde_json::from_str::<Value>(data).expect("json")["response"]["usage"].clone()
    }

    #[test]
    fn a_call_is_billable_exactly_when_the_debit_has_a_meter() {
        for cache_write_meter in [false, true] {
            for input in [0, 1, 7] {
                for cached in [0, 1, 7] {
                    for written in [0, 1, 3] {
                        for output in [0, 2] {
                            let usage = Usage {
                                unreadable: false,
                                input_tokens: input,
                                output_tokens: output,
                                total_tokens: input + output,
                                cached_tokens: cached.min(input),
                                cache_write_tokens: written.min(input - cached.min(input)),
                                reasoning_tokens: None,
                            };
                            let event = UsageEvent {
                                billing: crate::catalogue::Billing::Priced,
                                account_id: "a".into(),
                                model: "m".into(),
                                azp: None,
                                thread_id: None,
                                message_id: None,
                                project: None,
                                event_id: "e".into(),
                                operation: "responses",
                                provider: "p".into(),
                                duration_ms: 1,
                                first_token_ms: None,
                                occurred_at: chrono::Utc::now(),
                                prompt_tokens: usage.input_tokens,
                                completion_tokens: usage.output_tokens,
                                total_tokens: usage.total_tokens,
                                cached_tokens: usage.cached_tokens,
                                cache_write_tokens: usage.cache_write_tokens,
                                reasoning_tokens: None,
                                trace: None,
                                audio_ms: None,
                                billed_seconds: None,
                                upstream_audio_ms: None,
                                segments: None,
                                first_partial_ms: None,
                                input_chars: None,
                                audio_bytes: None,
                                voice: None,
                            };
                            let batch = Batch::with_cache_write_meter(
                                &event,
                                chrono::Utc::now(),
                                cache_write_meter,
                            );
                            assert_eq!(bills(&usage), batch.is_some(), "{usage:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_whole_body_gets_the_id_in_its_usage_and_nothing_else_changes() {
        let body = Bytes::from(
            json!({"id": "r1", "usage": {"input_tokens": 3, "output_tokens": 2}}).to_string(),
        );
        let stamped: Value = serde_json::from_slice(&stamp_body(body, ID)).expect("json");
        assert_eq!(
            stamped,
            json!({"id": "r1", "usage": {"input_tokens": 3, "output_tokens": 2, "billing_id": ID}})
        );
        let none = Bytes::from_static(b"{\"id\":\"r1\"}");
        assert_eq!(stamp_body(none.clone(), ID), none);
        let text = Bytes::from_static(b"not json");
        assert_eq!(stamp_body(text.clone(), ID), text);
    }

    #[test]
    fn the_terminal_event_is_stamped_wherever_the_network_cuts_it() {
        let stream = format!(
            ": ping\n\nevent: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}}\n\n{}",
            done(json!({"input_tokens": 3, "output_tokens": 2}))
        );
        for size in [1, 2, 3, 7, 16, 64, 1000] {
            let mut stamper = Stamper::new(ID.to_owned());
            let mut out = Vec::new();
            let pieces: Vec<&[u8]> = stream.as_bytes().chunks(size).collect();
            for (n, piece) in pieces.iter().enumerate() {
                // The terminal flag is true once the last piece, which completes the terminal event, arrives.
                let last = n + 1 == pieces.len();
                out.extend_from_slice(&stamper.push(piece, last, false));
            }
            if let Some(rest) = stamper.finish() {
                out.extend_from_slice(&rest);
            }
            let text = String::from_utf8(out).expect("utf-8");
            assert!(text.starts_with(": ping\n\nevent: response.output_text.delta\ndata: "));
            let end = text.rsplit("\n\n").nth(1).expect("the last event");
            assert!(
                end.starts_with("event: response.completed\ndata: "),
                "{size}: {end}"
            );
            assert_eq!(
                usage_of(end.as_bytes()),
                json!({"input_tokens": 3, "output_tokens": 2, "billing_id": ID}),
                "cut every {size} bytes"
            );
            assert!(text.ends_with("\n\n"));
        }
    }

    #[test]
    fn a_stamped_event_keeps_its_other_lines_and_crlf_endings() {
        let event = format!(
            "event: response.completed\r\nid: 7\r\ndata: {}\r\n\r\n",
            json!({"type": "response.completed", "response": {"usage": {"input_tokens": 1, "output_tokens": 1}}})
        );
        let mut stamper = Stamper::new(ID.to_owned());
        let out = stamper.push(event.as_bytes(), true, false);
        let text = std::str::from_utf8(&out).expect("utf-8");
        assert!(text.starts_with("event: response.completed\r\nid: 7\r\ndata: {"));
        assert!(text.ends_with("}\r\n\r\n"));
        assert_eq!(
            usage_of(text.replace('\r', "").as_bytes())["billing_id"],
            ID
        );
    }

    #[test]
    fn an_event_without_billable_usage_goes_on_byte_for_byte() {
        for usage in [
            json!({"input_tokens": 0, "output_tokens": 0}),
            json!({"unrelated": 1}),
            json!(null),
        ] {
            let event = done(usage);
            let mut stamper = Stamper::new(ID.to_owned());
            assert_eq!(
                &stamper.push(event.as_bytes(), true, false)[..],
                event.as_bytes()
            );
        }
        // A failure with no usage, and an `error` event.
        let failed = "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"id\":\"r\"}}\n\n";
        let mut stamper = Stamper::new(ID.to_owned());
        assert_eq!(
            &stamper.push(failed.as_bytes(), true, false)[..],
            failed.as_bytes()
        );
    }

    #[test]
    fn an_event_the_stream_ends_in_is_passed_on_at_the_end() {
        let event = done(json!({"input_tokens": 3, "output_tokens": 2}));
        let unfinished = event.trim_end_matches('\n');
        let mut stamper = Stamper::new(ID.to_owned());
        assert!(stamper.push(unfinished.as_bytes(), false, false).is_empty());
        let out = stamper.push(b"", true, true);
        assert_eq!(usage_of(&out)["billing_id"], ID);
    }

    #[test]
    fn only_terminal_events_with_billable_usage_are_tagged() {
        let usage = Usage {
            input_tokens: 4,
            output_tokens: 1,
            total_tokens: 5,
            ..Usage::default()
        };
        let meta = |usage| crate::tokens::ResponseMeta {
            usage,
            ..Default::default()
        };
        let mut events = vec![
            Event::Text("x".into()),
            Event::Created {
                id: None,
                created: None,
                meta: meta(Some(usage)),
            },
            Event::Done {
                ending: crate::event::Ending::Completed,
                meta: meta(Some(usage)),
            },
        ];
        tag(&mut events, ID);
        assert!(matches!(&events[1], Event::Created { meta, .. } if meta.billing_id.is_none()));
        assert!(
            matches!(&events[2], Event::Done { meta, .. } if meta.billing_id.as_deref() == Some(ID))
        );
        let mut none = vec![Event::Done {
            ending: crate::event::Ending::Completed,
            meta: meta(None),
        }];
        tag(&mut none, ID);
        assert!(matches!(&none[0], Event::Done { meta, .. } if meta.billing_id.is_none()));
    }
}

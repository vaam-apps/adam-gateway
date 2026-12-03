//! The encoder. Definite lengths and the shortest head, as RFC 8949 section 4.2.1 asks, with map keys in
//! ascending order, so one item has one encoding.

use crate::item::Item;

const UINT: u8 = 0;
const TEXT: u8 = 3;
const ARRAY: u8 = 4;
const MAP: u8 = 5;
const SIMPLE: u8 = 7;

fn head(out: &mut Vec<u8>, major: u8, n: u64) {
    let m = major << 5;
    // The casts keep the low bits the match arm has just bounded.
    match n {
        0..=23 => out.push(m | n as u8),
        24..=0xff => out.extend([m | 24, n as u8]),
        0x100..=0xffff => {
            out.push(m | 25);
            out.extend((n as u16).to_be_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            out.push(m | 26);
            out.extend((n as u32).to_be_bytes());
        }
        _ => {
            out.push(m | 27);
            out.extend(n.to_be_bytes());
        }
    }
}

fn text(out: &mut Vec<u8>, s: &str) {
    head(out, TEXT, s.len() as u64);
    out.extend(s.as_bytes());
}

fn uint(out: &mut Vec<u8>, n: u64) {
    head(out, UINT, n);
}

/// Append the encoding of `item` to `out`. One call is one whole item, never part of one.
pub fn encode(item: &Item, out: &mut Vec<u8>) {
    match item {
        Item::Text(s) => text(out, s),
        Item::Header { id, model, created } => {
            head(out, ARRAY, 2);
            uint(out, 1);
            head(out, MAP, if created.is_some() { 3 } else { 2 });
            uint(out, 0);
            text(out, id);
            uint(out, 1);
            text(out, model);
            if let Some(created) = created {
                uint(out, 2);
                uint(out, *created);
            }
        }
        Item::Trailer {
            stop,
            input_tokens,
            output_tokens,
            cached_input_tokens,
            reasoning_output_tokens,
        } => {
            head(out, ARRAY, 2);
            uint(out, 2);
            let n = 3
                + u64::from(cached_input_tokens.is_some())
                + u64::from(reasoning_output_tokens.is_some());
            head(out, MAP, n);
            uint(out, 0);
            uint(out, stop.code());
            uint(out, 1);
            uint(out, *input_tokens);
            uint(out, 2);
            uint(out, *output_tokens);
            if let Some(cached) = cached_input_tokens {
                uint(out, 3);
                uint(out, *cached);
            }
            if let Some(reasoning) = reasoning_output_tokens {
                uint(out, 4);
                uint(out, *reasoning);
            }
        }
        Item::Reasoning(s) => {
            head(out, ARRAY, 2);
            uint(out, 3);
            text(out, s);
        }
        Item::ToolCall {
            call_id,
            name,
            arguments,
        } => {
            head(out, ARRAY, 2);
            uint(out, 4);
            head(out, MAP, 3);
            uint(out, 0);
            text(out, call_id);
            uint(out, 1);
            text(out, name);
            uint(out, 2);
            text(out, arguments);
        }
        Item::Error {
            class,
            retryable,
            message,
        } => {
            head(out, ARRAY, 2);
            uint(out, 5);
            head(out, MAP, 3);
            uint(out, 0);
            uint(out, class.code());
            uint(out, 1);
            // `false` is 0xf4 and `true` is 0xf5.
            out.push((SIMPLE << 5) | if *retryable { 21 } else { 20 });
            uint(out, 2);
            text(out, message);
        }
        Item::KeepAlive => {
            head(out, ARRAY, 1);
            uint(out, 6);
        }
        Item::Unknown(kind) => {
            head(out, ARRAY, 1);
            uint(out, *kind);
        }
    }
}

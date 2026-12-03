//! The incremental decoder: push bytes as they arrive, get the whole items they complete, in order.
//! It holds at most one incomplete item. Only definite lengths are read, as the encoder writes only those.

use crate::item::{ErrorClass, Item, Stop};

/// An item larger than this is refused: no item of the layout comes near it (a tool call is bounded at 1 MiB).
const MAX_ITEM: usize = 4 << 20;
const MAX_DEPTH: usize = 8;

/// Why a stream could not be read. Names no byte of the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The bytes are not the CBOR this layout uses.
    Malformed,
    /// One item is larger than the bound.
    TooLarge,
    /// The stream ended inside an item.
    Truncated,
}

impl core::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Malformed => "the stream is not a compact answer stream",
            Self::TooLarge => "an item of the stream is too large",
            Self::Truncated => "the stream ended inside an item",
        })
    }
}

impl std::error::Error for DecodeError {}

#[derive(Debug)]
enum Value {
    Uint(u64),
    Text(String),
    Bool(bool),
    Array(Vec<Value>),
    Map(Vec<(Value, Value)>),
    /// Anything else a later version may add: skipped, never interpreted.
    Other,
}

/// `Ok(None)` when the bytes end inside the item.
fn parse(b: &[u8], depth: usize) -> Result<Option<(Value, usize)>, DecodeError> {
    if depth > MAX_DEPTH {
        return Err(DecodeError::Malformed);
    }
    let Some(&first) = b.first() else {
        return Ok(None);
    };
    let (major, info) = (first >> 5, first & 31);
    let (n, mut at) = match info {
        0..=23 => (u64::from(info), 1),
        24..=27 => {
            let len = 1usize << (info - 24);
            let Some(bytes) = b.get(1..=len) else {
                return Ok(None);
            };
            let mut n = 0u64;
            for byte in bytes {
                n = (n << 8) | u64::from(*byte);
            }
            (n, 1 + len)
        }
        // Reserved and indefinite lengths.
        _ => return Err(DecodeError::Malformed),
    };
    let value = match major {
        0 => Value::Uint(n),
        1 | 6 => Value::Other,
        2 | 3 => {
            let len = usize::try_from(n).map_err(|_| DecodeError::TooLarge)?;
            if len > MAX_ITEM {
                return Err(DecodeError::TooLarge);
            }
            let Some(bytes) = b.get(at..at + len) else {
                return Ok(None);
            };
            at += len;
            if major == 3 {
                Value::Text(
                    core::str::from_utf8(bytes)
                        .map_err(|_| DecodeError::Malformed)?
                        .to_owned(),
                )
            } else {
                Value::Other
            }
        }
        4 | 5 => {
            let count = usize::try_from(n).map_err(|_| DecodeError::TooLarge)?;
            // Each element is at least one byte, so a count above the bound cannot be honest.
            if count > MAX_ITEM {
                return Err(DecodeError::TooLarge);
            }
            let mut out = Vec::new();
            for _ in 0..(if major == 5 { count * 2 } else { count }) {
                let Some((v, used)) = parse(&b[at..], depth + 1)? else {
                    return Ok(None);
                };
                at += used;
                out.push(v);
            }
            if major == 4 {
                Value::Array(out)
            } else {
                // A map head counts pairs, so the elements read are always even. A map that did not
                // pair up is refused, never read with its last element dropped.
                if out.len() % 2 != 0 {
                    return Err(DecodeError::Malformed);
                }
                let mut pairs = Vec::with_capacity(count);
                let mut it = out.into_iter();
                while let (Some(k), Some(v)) = (it.next(), it.next()) {
                    pairs.push((k, v));
                }
                Value::Map(pairs)
            }
        }
        _ => match info {
            20 => Value::Bool(false),
            21 => Value::Bool(true),
            // Floats, null, undefined: their head already held their length.
            _ => Value::Other,
        },
    };
    Ok(Some((value, at)))
}

fn get(pairs: &[(Value, Value)], key: u64) -> Option<&Value> {
    pairs
        .iter()
        .find(|(k, _)| matches!(k, Value::Uint(k) if *k == key))
        .map(|(_, v)| v)
}

fn uint(pairs: &[(Value, Value)], key: u64) -> Option<u64> {
    match get(pairs, key)? {
        Value::Uint(n) => Some(*n),
        _ => None,
    }
}

fn string(pairs: &[(Value, Value)], key: u64) -> Option<String> {
    match get(pairs, key)? {
        Value::Text(s) => Some(s.clone()),
        _ => None,
    }
}

fn item(value: Value) -> Result<Item, DecodeError> {
    let Value::Array(parts) = value else {
        return match value {
            Value::Text(s) => Ok(Item::Text(s)),
            _ => Err(DecodeError::Malformed),
        };
    };
    let Some(Value::Uint(kind)) = parts.first() else {
        return Err(DecodeError::Malformed);
    };
    let map = match parts.get(1) {
        Some(Value::Map(m)) => Some(m.as_slice()),
        _ => None,
    };
    Ok(match (*kind, map) {
        (1, Some(m)) => Item::Header {
            id: string(m, 0).ok_or(DecodeError::Malformed)?,
            model: string(m, 1).ok_or(DecodeError::Malformed)?,
            created: uint(m, 2),
        },
        (2, Some(m)) => Item::Trailer {
            stop: Stop::from_code(uint(m, 0).ok_or(DecodeError::Malformed)?),
            input_tokens: uint(m, 1).ok_or(DecodeError::Malformed)?,
            output_tokens: uint(m, 2).ok_or(DecodeError::Malformed)?,
            cached_input_tokens: uint(m, 3),
            reasoning_output_tokens: uint(m, 4),
        },
        (3, None) => match parts.get(1) {
            Some(Value::Text(s)) => Item::Reasoning(s.clone()),
            _ => return Err(DecodeError::Malformed),
        },
        (4, Some(m)) => Item::ToolCall {
            call_id: string(m, 0).ok_or(DecodeError::Malformed)?,
            name: string(m, 1).ok_or(DecodeError::Malformed)?,
            arguments: string(m, 2).ok_or(DecodeError::Malformed)?,
        },
        (5, Some(m)) => Item::Error {
            class: ErrorClass::from_code(uint(m, 0).ok_or(DecodeError::Malformed)?),
            retryable: matches!(get(m, 1), Some(Value::Bool(true))),
            message: string(m, 2).unwrap_or_default(),
        },
        (6, _) => Item::KeepAlive,
        // Kind 0 and kinds 7 and up are reserved: a client skips what it does not know.
        (other, _) => Item::Unknown(other),
    })
}

/// Reads a stream as it arrives.
#[derive(Debug, Default)]
pub struct Decoder {
    buf: Vec<u8>,
    closed: bool,
}

impl Decoder {
    /// A decoder that has read nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes; get back the items they complete. An item the bytes only start waits for the next call.
    ///
    /// # Errors
    /// [`DecodeError`] when the bytes are not this layout. The decoder is unusable after an error.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Item>, DecodeError> {
        self.push_framed(bytes).map(|(items, _)| items)
    }

    /// Like [`Decoder::push`], and also says how many bytes the returned items fill. The count is from the first byte the
    /// decoder still held before this call (a half item an earlier call left) so a caller that keeps every byte it pushed and
    /// not yet sent can cut `held[..used]` and send whole items only. The edge's WebSocket bridge does this: one frame is the
    /// whole items one read completed.
    ///
    /// # Errors
    /// [`DecodeError`] as [`Decoder::push`].
    pub fn push_framed(&mut self, bytes: &[u8]) -> Result<(Vec<Item>, usize), DecodeError> {
        self.buf.extend_from_slice(bytes);
        let mut items = Vec::new();
        let mut at = 0;
        while let Some((value, used)) = parse(&self.buf[at..], 0)? {
            at += used;
            let item = item(value)?;
            self.closed |= item.is_closing();
            items.push(item);
        }
        self.buf.drain(..at);
        if self.buf.len() > MAX_ITEM {
            return Err(DecodeError::TooLarge);
        }
        Ok((items, at))
    }

    /// Whether a trailer or an error has been read: the answer is complete, or ended with a stated error.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// The stream ended. An answer is whole only if its closing item came and no item is half read.
    ///
    /// # Errors
    /// [`DecodeError::Truncated`] when it was cut: inside an item, or before the closing item.
    pub fn finish(&self) -> Result<(), DecodeError> {
        if self.buf.is_empty() && self.closed {
            Ok(())
        } else {
            Err(DecodeError::Truncated)
        }
    }
}

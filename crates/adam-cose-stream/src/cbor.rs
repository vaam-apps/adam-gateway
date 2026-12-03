//! Deterministic CBOR (RFC 8949, section 4.2.1), as much of it as the profile uses. A message is accepted only when it is
//! its own deterministic encoding, so a signed value has one byte form.

use ciborium::Value;

fn head(major: u8, n: u64, out: &mut Vec<u8>) {
    let m = major << 5;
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

fn go(v: &Value, out: &mut Vec<u8>) -> Option<()> {
    match v {
        Value::Integer(i) => {
            let i = i128::from(*i);
            if i >= 0 {
                head(0, u64::try_from(i).ok()?, out);
            } else {
                head(1, u64::try_from(-1 - i).ok()?, out);
            }
        }
        Value::Bytes(b) => {
            head(2, b.len() as u64, out);
            out.extend(b);
        }
        Value::Text(t) => {
            head(3, t.len() as u64, out);
            out.extend(t.as_bytes());
        }
        Value::Array(a) => {
            head(4, a.len() as u64, out);
            for x in a {
                go(x, out)?;
            }
        }
        Value::Map(m) => {
            let mut entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(m.len());
            for (k, x) in m {
                let (mut kb, mut xb) = (Vec::new(), Vec::new());
                go(k, &mut kb)?;
                go(x, &mut xb)?;
                entries.push((kb, xb));
            }
            entries.sort();
            if entries.windows(2).any(|w| w[0].0 == w[1].0) {
                return None;
            }
            head(5, entries.len() as u64, out);
            for (k, x) in entries {
                out.extend(k);
                out.extend(x);
            }
        }
        Value::Bool(b) => out.push(if *b { 0xf5 } else { 0xf4 }),
        Value::Null => out.push(0xf6),
        // floats, tags and the rest are not part of the profile
        _ => return None,
    }
    Some(())
}

/// The deterministic encoding of `v`, or `None` for a value the profile does not use.
#[must_use]
pub fn encode(v: &Value) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    go(v, &mut out)?;
    Some(out)
}

/// Exactly one item, and only if the bytes are its own deterministic encoding.
#[must_use]
pub fn strict(bytes: &[u8]) -> Option<Value> {
    let mut cur = bytes;
    let v: Value = ciborium::de::from_reader(&mut cur).ok()?;
    if !cur.is_empty() || encode(&v)? != bytes {
        return None;
    }
    Some(v)
}

/// What reading one item off the front of a CBOR sequence can say.
#[derive(Debug, PartialEq)]
pub enum Next {
    /// An item, its exact bytes, and what follows.
    Item(Value, usize),
    /// The bytes end inside an item.
    Short,
    /// The bytes are not deterministic CBOR.
    Malformed,
}

/// One item from the front of a CBOR sequence.
#[must_use]
pub fn next_item(buf: &[u8]) -> Next {
    let mut cur = buf;
    match ciborium::de::from_reader::<Value, _>(&mut cur) {
        Ok(v) => {
            let used = buf.len() - cur.len();
            match encode(&v) {
                Some(e) if e == buf[..used] => Next::Item(v, used),
                _ => Next::Malformed,
            }
        }
        Err(ciborium::de::Error::Io(_)) => Next::Short,
        Err(_) => Next::Malformed,
    }
}

/// An integer-keyed map entry.
#[must_use]
pub fn get(v: &Value, k: i64) -> Option<&Value> {
    let Value::Map(m) = v else { return None };
    m.iter()
        .find(|(a, _)| matches!(a, Value::Integer(i) if i128::from(*i) == i128::from(k)))
        .map(|(_, b)| b)
}

/// An integer as `i64`.
#[must_use]
pub fn as_int(v: &Value) -> Option<i64> {
    match v {
        Value::Integer(i) => i64::try_from(i128::from(*i)).ok(),
        _ => None,
    }
}

/// An integer value.
#[must_use]
pub fn int(i: i64) -> Value {
    Value::Integer(i.into())
}

/// A text value.
#[must_use]
pub fn text(s: &str) -> Value {
    Value::Text(s.into())
}

/// A byte-string value.
#[must_use]
pub fn bytes(b: &[u8]) -> Value {
    Value::Bytes(b.to_vec())
}

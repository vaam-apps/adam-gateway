//! The shared vectors, `docs/adr/vectors/llm-stream/items.json`: the encoder writes exactly the bytes, the
//! decoder reads them back (whole, one byte at a time, and in odd pieces), and refuses what is listed.

use adam_llm_stream::{DecodeError, Decoder, ErrorClass, Item, Stop, encode};
use serde_json::Value;

fn vectors() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/adr/vectors/llm-stream/items.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).expect("vectors file")).expect("json")
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn s(v: &Value, k: &str) -> String {
    v[k].as_str().expect(k).to_owned()
}

fn n(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}

fn item_of(v: &Value) -> Item {
    match v["kind"].as_str().expect("kind") {
        "header" => Item::Header {
            id: s(v, "id"),
            model: s(v, "model"),
            created: n(v, "created"),
        },
        "text" => Item::Text(s(v, "text")),
        "trailer" => Item::Trailer {
            stop: Stop::from_code(n(v, "stop").expect("stop")),
            input_tokens: n(v, "input").expect("input"),
            output_tokens: n(v, "output").expect("output"),
            cached_input_tokens: n(v, "cached"),
            reasoning_output_tokens: n(v, "reasoning"),
        },
        "reasoning" => Item::Reasoning(s(v, "text")),
        "tool_call" => Item::ToolCall {
            call_id: s(v, "call_id"),
            name: s(v, "name"),
            arguments: s(v, "arguments"),
        },
        "error" => Item::Error {
            class: ErrorClass::from_code(n(v, "class").expect("class")),
            retryable: v["retryable"].as_bool().expect("retryable"),
            message: s(v, "message"),
        },
        "keep_alive" => Item::KeepAlive,
        other => panic!("kind {other}"),
    }
}

#[test]
fn the_encoder_writes_the_vectors_exactly() {
    for v in vectors()["items"].as_array().expect("items") {
        let mut out = Vec::new();
        encode(&item_of(&v["item"]), &mut out);
        assert_eq!(out, unhex(v["hex"].as_str().expect("hex")), "{}", v["name"]);
    }
}

#[test]
fn the_decoder_reads_the_vectors_whole_and_a_byte_at_a_time() {
    for v in vectors()["items"].as_array().expect("items") {
        let want = item_of(&v["item"]);
        let bytes = unhex(v["hex"].as_str().expect("hex"));
        assert_eq!(
            Decoder::new().push(&bytes).expect("whole"),
            std::slice::from_ref(&want),
            "{}",
            v["name"]
        );
        let mut d = Decoder::new();
        let mut got = Vec::new();
        for b in &bytes {
            got.extend(d.push(&[*b]).expect("byte"));
        }
        assert_eq!(got, [want], "{} by byte", v["name"]);
    }
}

#[test]
fn a_stream_of_all_the_items_reads_in_odd_pieces() {
    let items: Vec<Item> = vectors()["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|v| item_of(&v["item"]))
        .collect();
    let mut bytes = Vec::new();
    for item in &items {
        encode(item, &mut bytes);
    }
    for piece in [1, 2, 3, 5, 7, 13, bytes.len()] {
        let mut d = Decoder::new();
        let mut got = Vec::new();
        for chunk in bytes.chunks(piece) {
            got.extend(d.push(chunk).expect("push"));
        }
        assert_eq!(got, items, "pieces of {piece}");
    }
}

#[test]
fn an_unknown_kind_is_skipped_not_refused() {
    for v in vectors()["unknown"].as_array().expect("unknown") {
        let got = Decoder::new()
            .push(&unhex(v["hex"].as_str().expect("hex")))
            .expect("push");
        assert_eq!(
            got,
            [Item::Unknown(n(v, "kind").expect("kind"))],
            "{}",
            v["name"]
        );
    }
}

#[test]
fn what_is_not_this_layout_is_refused() {
    for v in vectors()["refused"].as_array().expect("refused") {
        let err = Decoder::new().push(&unhex(v["hex"].as_str().expect("hex")));
        assert_eq!(err, Err(DecodeError::Malformed), "{}", v["name"]);
    }
}

#[test]
fn an_unknown_map_key_is_ignored() {
    // A header with an extra key 9.
    let bytes = unhex("8201a40062723101616d02050963787878");
    let got = Decoder::new().push(&bytes).expect("push");
    assert_eq!(
        got,
        [Item::Header {
            id: "r1".into(),
            model: "m".into(),
            created: Some(5)
        }]
    );
}

#[test]
fn only_a_closing_item_makes_a_stream_whole() {
    let mut d = Decoder::new();
    d.push(&unhex("8201a20062723101616d624869")).expect("push");
    assert_eq!(d.finish(), Err(DecodeError::Truncated));
    d.push(&unhex("8202a3000001070203")).expect("push");
    assert!(d.is_closed());
    assert_eq!(d.finish(), Ok(()));
    // Cut inside an item.
    let mut d = Decoder::new();
    d.push(&unhex("8202a30000")).expect("push");
    assert_eq!(d.finish(), Err(DecodeError::Truncated));
}

#[test]
fn a_long_text_uses_the_longer_heads() {
    for len in [23usize, 24, 255, 256, 65_535, 65_536] {
        let text = "a".repeat(len);
        let mut out = Vec::new();
        encode(&Item::Text(text.clone()), &mut out);
        let head = match len {
            23 => 1,
            24 | 255 => 2,
            256 | 65_535 => 3,
            _ => 5,
        };
        assert_eq!(out.len(), head + len);
        assert_eq!(Decoder::new().push(&out).expect("push"), [Item::Text(text)]);
    }
}

#[test]
fn an_item_over_the_bound_is_refused() {
    // A text head that claims 5 MiB.
    assert_eq!(
        Decoder::new().push(&[0x7a, 0x00, 0x50, 0x00, 0x00]),
        Err(DecodeError::TooLarge)
    );
}

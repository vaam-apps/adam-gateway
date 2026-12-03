//! `Decoder::push_framed`: the bytes a read completed are whole items, whatever the cuts.

use adam_llm_stream::{Decoder, Item, Stop, encode};

fn stream() -> Vec<u8> {
    let mut out = Vec::new();
    for item in [
        Item::Header {
            id: "r1".into(),
            model: "m".into(),
            created: Some(1),
        },
        Item::Text("Hello".into()),
        Item::Text(" world".into()),
        Item::Trailer {
            stop: Stop::Stop,
            input_tokens: 3,
            output_tokens: 2,
            cached_input_tokens: None,
            reasoning_output_tokens: None,
        },
    ] {
        encode(&item, &mut out);
    }
    out
}

/// A caller that keeps what it pushed and cuts `held[..used]` sends only whole items, and every byte exactly once.
#[test]
fn the_counted_bytes_are_whole_items_for_every_cut() {
    let whole = stream();
    for cut in 1..=whole.len() {
        let mut decoder = Decoder::new();
        let (mut held, mut sent, mut items) = (Vec::new(), Vec::new(), 0);
        for piece in whole.chunks(cut) {
            held.extend_from_slice(piece);
            let (got, used) = decoder.push_framed(piece).expect("a compact stream");
            items += got.len();
            // each frame decodes alone: it starts and ends on an item boundary
            let frame: Vec<u8> = held.drain(..used).collect();
            let mut alone = Decoder::new();
            assert_eq!(
                alone.push(&frame).expect("whole items").len(),
                got.len(),
                "cut {cut}"
            );
            sent.extend_from_slice(&frame);
        }
        assert_eq!((items, &sent, held.len()), (4, &whole, 0), "cut {cut}");
        assert!(decoder.is_closed());
    }
}

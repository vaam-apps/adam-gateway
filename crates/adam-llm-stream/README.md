# adam-llm-stream

The compact answer stream of ADR-0058: the items of
`application/cbor-seq` (`Another-Stream: llm/1`), an encoder, an incremental decoder and the flush rule. It is pure: no
I/O, no clock, no async runtime and no dependency. The gateway uses it to write a stream. An app's Rust core uses it to
read one.

| Piece | What it does |
|---|---|
| `Item` | The seven items: header, text, trailer, reasoning, tool call, error, keep-alive. `Unknown(kind)` is what a decoder returns for a kind it does not know. |
| `encode(&Item, &mut Vec<u8>)` | Writes one whole item, with definite lengths and map keys in ascending order, so an item has one encoding. |
| `Decoder::push`, `finish`, `is_closed` | Takes bytes as they arrive and returns the whole items they complete. `finish` fails unless a trailer or an error item came and no item is half read. |
| `Batcher` | The flush rule. The first delta goes out at once. A later batch flushes 50 ms after it opened, whatever its size. Sixteen deltas or 8 KiB flush it early. A count never flushes alone. |
| `Flushed::lateness`, `is_late` | How long after it was due a flush ran, and whether it ran more than 100 ms after the batch opened (`llm_flush_late_total`). |

`Batcher` takes `now` as a `Duration` from the caller's own clock and tells the caller when to wake (`deadline`). A test
with a paused clock checks the rule to the millisecond (`crates/adam-gateway/tests/compact.rs`).

A decoder skips an array of a kind it does not know and ignores a map key it does not know. A client never relies on
where a batch ends.

## Vectors

`docs/adr/vectors/llm-stream/items.json` holds each item as hex computed by hand from RFC 8949, not by the encoder. It also lists the unknown kinds to skip and the bytes to refuse. `tests/vectors.rs` encodes and decodes them (whole, a byte at a time
and in odd pieces).

```sh
cargo test -p adam-llm-stream
```

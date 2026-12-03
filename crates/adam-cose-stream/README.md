# adam-cose-stream

The codec of `application/vnd.another.cose-stream+cbor-seq` (ADR-0034 B10).
Pure: no I/O, no async runtime, no HTTP types. The edge, the apps' Rust core and the spikes use the same bytes.

| Piece | What |
|---|---|
| `HeaderItem::parse`, `HeaderItem::verify` | the header item (a `COSE_Sign1` with protected `{1: alg, 4: kid, -70000: -16}`, `alg` Ed25519 `-19` or ESP256 `-9` for a P-256 key; the key's type must agree): structure first, then its signature under a key and its claims against the request (`Expect`) |
| `StreamBody::push`, `finish` | the incremental decoder: push bytes as they arrive, get only the chunks that verified, in order; `mode=single` compares the digest, `mode=sig` verifies each chunk's signature, chained to the one before (`"AnotherStreamChunk/1"` context) |
| `encode_stream`, `encode_stream_with` | the encoder, for either algorithm (`Params::alg`): the caller supplies the signing function, which may wait (a keystore); the crate holds no private key |
| `cbor` | deterministic CBOR (RFC 8949 4.2.1): `strict`, `encode`, `next_item` |
| `Key`, `sha256`, `to_be_signed` | the public key of a sealed record and the two things every signature covers; shared with the single-message profile of `another-edge` (`src/cose.rs`), which stays there |

Errors are `Error`, with a `class()` (`Refused` or `TooLarge`) and the vectors' names (`as_str`); an error never holds the bytes it refused.

The tests run the shared vectors, `docs/adr/vectors/cose-signatures/streams.json` (Ed25519) and `streams-p256.json` (ESP256, written by the test `write_the_vectors`, never by hand): the honest streams (fed whole, a byte at a time and
in odd pieces), `mode=single`, every refused cut, swap and copy, and a round trip of the encoder.

```sh
cargo test -p adam-cose-stream
```

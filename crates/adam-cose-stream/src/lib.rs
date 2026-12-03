//! The codec of `application/vnd.another.cose-stream+cbor-seq` (ADR-0034 B10).
//!
//! Pure: no I/O, no async runtime, no HTTP types. [`HeaderItem`] and [`StreamHeader`] decide on the header alone;
//! [`StreamBody`] takes bytes as they arrive and returns only chunks that verified; [`encode_stream`] writes what a client
//! sends. The vectors of `docs/adr/vectors/cose-signatures/streams.json` are this crate's tests.

pub mod cbor;
mod decode;
mod encode;
mod error;
mod key;

pub use decode::{
    Alg, Expect, HeaderItem, KID_LEN, MAX_HEADER_B64, MEDIA_TYPE, Mode, StreamBody, StreamHeader,
};
pub use encode::{Encoded, Params, encode_stream, encode_stream_with};
pub use error::{Class, Error};
pub use key::{Key, sha256, to_be_signed};

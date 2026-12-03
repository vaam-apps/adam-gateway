//! The signed stream's codec is `adam-cose-stream` (a crate of its own: the edge, the apps' Rust core and the spikes share
//! it). This module is what the edge adds: the codec's errors as the edge's reasons.

pub use adam_cose_stream::{
    Expect, HeaderItem, MAX_HEADER_B64, MEDIA_TYPE, Mode, StreamBody, StreamHeader,
};

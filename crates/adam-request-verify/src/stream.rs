//! The signed body's codec is `adam-cose-stream` (a crate of its own: the edge, the apps' Rust core and the spikes share
//! it). One media type, `application/vnd.another.cose+cbor-seq; v=1`, carries two forms: a **stream** (item 0, the signed
//! configuration; item 1, the header; then chained chunks) and a **single message** (one `COSE_Sign1` with the body
//! attached). [`Incoming`] tells them apart by the first item. This module re-exports the codec; the decision is
//! [`crate::verify`].

pub use adam_cose_stream::{
    Expect, Form, Incoming, MAX_HEADER_B64, MEDIA_TYPE, MediaType, Message, StreamBody,
    StreamHeader, Verified,
};

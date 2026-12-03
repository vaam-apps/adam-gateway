//! The compact answer stream of ADR-0058: the
//! items of `application/cbor-seq` (`Another-Stream: llm/1`), their encoder, an incremental decoder and the
//! flush rule (the first token at once, then at least every 50 ms). Pure: no I/O, no clock, no async runtime;
//! time is a [`core::time::Duration`] the caller reads from its own clock.

mod batch;
mod decode;
mod encode;
mod item;

pub use batch::{Batcher, Flushed, MAX_BATCH_BYTES, MAX_BATCH_DELTAS, MAX_WAIT};
pub use decode::{DecodeError, Decoder};
pub use encode::encode;
pub use item::{ErrorClass, Item, Stop};

/// The response media type. It takes no parameter (RFC 8742, section 6.1).
pub const MEDIA_TYPE: &str = "application/cbor-seq";
/// The response header that carries the layout version.
pub const VERSION_HEADER: &str = "another-stream";
/// The layout version a client of this crate understands.
pub const VERSION: &str = "llm/1";
/// A keep-alive goes out after this much silence, so an idle timeout upstream of the app stays quiet.
pub const KEEP_ALIVE_AFTER: core::time::Duration = core::time::Duration::from_secs(15);

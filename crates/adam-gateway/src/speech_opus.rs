//! Opus to PCM for the live dictation session (`GET {speech}/stream`, `speech_stream.rs`): one packet in, 16 kHz mono samples out.
//!
//! The decoder is `opus-decoder`, pure Rust with no `unsafe` and no C, so the static musl image and its distroless base are
//! unchanged (see `Cargo.toml` for its checks). It decodes what a stranger sends, so three limits stand in front of it: a packet
//! over [`MAX_PACKET`] bytes is refused unread, a packet the decoder cannot read is [`BadAudio`], and a panic inside the decoder is
//! caught and is [`BadAudio`] too (the session ends; the process does not). Nothing of a packet is logged or kept.

use std::panic::{AssertUnwindSafe, catch_unwind};

use opus_decoder::OpusDecoder;

/// The sample rate of the session, which is the rate the decoder is asked to produce, whatever rate the encoder used.
pub const RATE: u32 = 16_000;

/// The most bytes of one Opus packet the gateway reads. One frame of Opus is at most 1275 bytes; a packet of several frames
/// is more, and a client of this route sends 20 ms packets, a few hundred bytes each.
pub const MAX_PACKET: usize = 4096;

/// A packet that is not Opus, is too large, or could not be decoded. Names nothing of the bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the audio could not be decoded")]
pub struct BadAudio;

/// A decoder for one session: mono, [`RATE`].
pub struct OpusPcm {
    decoder: OpusDecoder,
    out: Vec<i16>,
}

impl OpusPcm {
    /// A decoder for one session.
    ///
    /// # Errors
    /// [`BadAudio`] when the decoder cannot be made (it can for mono at 16 kHz; this keeps the type honest).
    pub fn new() -> Result<Self, BadAudio> {
        let decoder = OpusDecoder::new(RATE, 1).map_err(|_| BadAudio)?;
        let out = vec![0; decoder.max_frame_size_per_channel()];
        Ok(Self { decoder, out })
    }

    /// Decode one packet to samples. A packet that decodes to nothing is `BadAudio`: a client has no reason to send one, and
    /// the decoder's loss concealment (an empty packet) is never asked for.
    ///
    /// # Errors
    /// [`BadAudio`] for an empty or oversized packet, a packet the decoder refuses, or a decoder that panicked.
    pub fn decode(&mut self, packet: &[u8]) -> Result<&[i16], BadAudio> {
        if packet.is_empty() || packet.len() > MAX_PACKET {
            return Err(BadAudio);
        }
        let Self { decoder, out } = self;
        // The decoder's state may be half updated by a panic: the session ends, and the decoder with it.
        let written = catch_unwind(AssertUnwindSafe(|| decoder.decode(packet, out, false)))
            .map_err(|_| BadAudio)?
            .map_err(|_| BadAudio)?;
        if written == 0 || written > out.len() {
            return Err(BadAudio);
        }
        Ok(&self.out[..written])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The packets of `tests/fixtures/speech_tone_silence.opus-packets` (see `tests/speech_stream.rs` for where they come from).
    #[test]
    fn the_fixture_decodes_to_20_ms_of_16_khz_samples_a_packet_loud_then_quiet() {
        let bytes = include_bytes!("../tests/fixtures/speech_tone_silence.opus-packets");
        let mut decoder = OpusPcm::new().unwrap();
        let (mut at, mut loud, mut count) = (0, Vec::new(), 0);
        while at < bytes.len() {
            let len = usize::from(u16::from_be_bytes([bytes[at], bytes[at + 1]]));
            let samples = decoder.decode(&bytes[at + 2..at + 2 + len]).unwrap();
            assert_eq!(samples.len(), 320);
            let energy: u64 = samples
                .iter()
                .map(|s| u64::from(s.unsigned_abs()).pow(2))
                .sum();
            loud.push(energy / 320 > 400 * 400);
            at += 2 + len;
            count += 1;
        }
        assert_eq!(count, 91);
        // About a second of tone, then quiet to the end.
        assert!(loud[10..45].iter().all(|l| *l), "{loud:?}");
        assert!(loud[60..].iter().all(|l| !*l), "{loud:?}");
    }

    #[test]
    fn nothing_that_is_not_a_packet_is_decoded_and_nothing_panics() {
        let mut decoder = OpusPcm::new().unwrap();
        assert_eq!(decoder.decode(&[]), Err(BadAudio));
        assert_eq!(decoder.decode(&vec![0; MAX_PACKET + 1]), Err(BadAudio));
        // Every one-byte packet and a run of noise: an error or samples, never a panic.
        for byte in 0..=255_u8 {
            let _ = decoder.decode(&[byte]);
            let _ = decoder.decode(&[byte, byte ^ 0x5a, 0xff, 0x00, byte]);
        }
        let noise: Vec<u8> = (0..400_u32)
            .map(|i| u8::try_from(i.wrapping_mul(2_654_435_761) >> 24).unwrap_or(0))
            .collect();
        let _ = decoder.decode(&noise);
    }
}

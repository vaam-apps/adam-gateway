//! The length of the audio a caller uploads, which is what the gateway bills (`audio.seconds`).
//!
//! The gateway decodes nothing. It reads the header of a **WAV** file and counts the bytes of its `data` chunk: with the
//! sample rate, the channels and the sample size, those bytes give the duration exactly. The length is never taken from a
//! field that says it (the RIFF size, a `data` size past the end of the file, the header's average byte rate), because the
//! caller writes those and the bill follows the length. The caller can still lie about nothing it can make the gateway
//! believe: a shorter `data` chunk is a shorter bill, and what is not in the file is not counted.
//!
//! Any other format is refused with a 400 that lists the accepted ones ([`ACCEPTED`]): a compressed file's duration is in
//! its frames, and a header that a caller can forge is not a measure. OGG/Opus is the next format; it is not read here.

use bytes::Bytes;

/// The formats the gateway can measure, for the refusal that lists them.
pub const ACCEPTED: &str = "WAV (PCM or IEEE float)";

/// The content type the gateway tells an upstream for a WAV file.
pub const WAV_CONTENT_TYPE: &str = "audio/wav";

/// The sample rate of the raw PCM the `Transcriber` port takes (the live session of the next slice).
pub const PCM_RATE: u32 = 16_000;

/// A file that was measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Measured {
    /// The audio's length in milliseconds, rounded up.
    pub duration_ms: u64,
}

impl Measured {
    /// The seconds the call is billed: the duration rounded up to a whole second, at least one.
    #[must_use]
    pub fn billed_seconds(self) -> u64 {
        self.duration_ms.div_ceil(1000).max(1)
    }
}

/// Why a file could not be measured. A fixed sentence each, never a byte of the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Unmeasurable {
    /// Not a RIFF/WAVE file.
    #[error("the file is not a WAV file")]
    NotWav,
    /// A WAV file whose header or chunks cannot be read.
    #[error("the WAV header is damaged")]
    Damaged,
    /// A WAV file whose samples are not PCM or IEEE float (a compressed one).
    #[error("the WAV file is compressed")]
    Compressed,
    /// A WAV file with no audio in it.
    #[error("the audio is empty")]
    Empty,
}

/// The duration of a WAV file, from its header and the bytes it has.
///
/// # Errors
/// [`Unmeasurable`] when the bytes are not a WAV file of PCM or float samples with some audio in it.
pub fn measure(file: &[u8]) -> Result<Measured, Unmeasurable> {
    if file.len() < 12 || &file[0..4] != b"RIFF" || &file[8..12] != b"WAVE" {
        return Err(Unmeasurable::NotWav);
    }
    let le16 = |at: usize| u16::from_le_bytes([file[at], file[at + 1]]);
    let le32 = |at: usize| u32::from_le_bytes([file[at], file[at + 1], file[at + 2], file[at + 3]]);
    // (rate, bytes per frame), once the `fmt ` chunk is read.
    let mut format: Option<(u32, u64)> = None;
    let mut at = 12_usize;
    while at + 8 <= file.len() {
        let id = &file[at..at + 4];
        let declared = u64::from(le32(at + 4));
        let body = at + 8;
        let available = u64::try_from(file.len() - body).unwrap_or(u64::MAX);
        if id == b"fmt " {
            if declared < 16 || available < 16 {
                return Err(Unmeasurable::Damaged);
            }
            let tag = le16(body);
            let channels = u64::from(le16(body + 2));
            let rate = le32(body + 4);
            let block_align = u64::from(le16(body + 12));
            let bits = u64::from(le16(body + 14));
            // 1 is PCM, 3 is IEEE float, 0xFFFE is "extensible": its sub-format is read below.
            let pcm_like = match tag {
                1 | 3 => true,
                0xFFFE => declared >= 40 && available >= 40 && matches!(le16(body + 24), 1 | 3),
                _ => false,
            };
            if !pcm_like {
                return Err(Unmeasurable::Compressed);
            }
            // A frame is the channels' samples at one instant. The header's own `block_align` and byte rate are not trusted:
            // the frame size is worked out from the channels and the sample size, and the header has to agree.
            if channels == 0 || channels > 32 || rate == 0 || rate > 768_000 {
                return Err(Unmeasurable::Damaged);
            }
            if !matches!(bits, 8 | 16 | 24 | 32 | 64) {
                return Err(Unmeasurable::Damaged);
            }
            let frame = channels * bits / 8;
            if block_align != frame {
                return Err(Unmeasurable::Damaged);
            }
            format = Some((rate, frame));
        } else if id == b"data" {
            let Some((rate, frame)) = format else {
                // `data` before `fmt `: not written by anything that matters, and not measurable here.
                return Err(Unmeasurable::Damaged);
            };
            // A streamed file writes 0 or 0xFFFFFFFF as the size: what the file has is the data. A size past the end of the
            // file counts only what is there.
            let size = if declared == 0 || declared == u64::from(u32::MAX) {
                available
            } else {
                declared.min(available)
            };
            let frames = size / frame;
            if frames == 0 {
                return Err(Unmeasurable::Empty);
            }
            let ms = (u128::from(frames) * 1000).div_ceil(u128::from(rate));
            return Ok(Measured {
                duration_ms: u64::try_from(ms).unwrap_or(u64::MAX),
            });
        }
        // Chunks are padded to an even size.
        let step = declared.saturating_add(declared & 1).saturating_add(8);
        match usize::try_from(step)
            .ok()
            .and_then(|step| at.checked_add(step))
        {
            Some(next) => at = next,
            None => break,
        }
    }
    Err(if format.is_some() {
        Unmeasurable::Empty
    } else {
        Unmeasurable::Damaged
    })
}

/// The duration of raw PCM (16 kHz, mono, signed 16-bit little endian), in milliseconds rounded up.
#[must_use]
pub fn pcm_duration_ms(pcm: &[u8]) -> u64 {
    let samples = u64::try_from(pcm.len() / 2).unwrap_or(u64::MAX);
    (samples * 1000).div_ceil(u64::from(PCM_RATE))
}

/// Raw PCM (16 kHz, mono, s16le) as a WAV file, for an upstream whose API takes a file.
#[must_use]
pub fn wav_of_pcm(pcm: &[u8]) -> Bytes {
    // The `data` size is a 32-bit number; a call of this size is hours of audio and the door's limits are far below it.
    let size = u32::try_from(pcm.len()).unwrap_or(u32::MAX);
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&size.saturating_add(36).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1_u16.to_le_bytes()); // mono
    wav.extend_from_slice(&PCM_RATE.to_le_bytes());
    wav.extend_from_slice(&(PCM_RATE * 2).to_le_bytes()); // bytes per second
    wav.extend_from_slice(&2_u16.to_le_bytes()); // bytes per frame
    wav.extend_from_slice(&16_u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&size.to_le_bytes());
    wav.extend_from_slice(pcm);
    Bytes::from(wav)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PCM WAV file of `frames` frames.
    fn wav(rate: u32, channels: u16, bits: u16, frames: u32) -> Vec<u8> {
        let frame = u32::from(channels) * u32::from(bits) / 8;
        let size = frames * frame;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + size).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16_u32.to_le_bytes());
        out.extend_from_slice(&1_u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * frame).to_le_bytes());
        out.extend_from_slice(&(frame as u16).to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&size.to_le_bytes());
        out.resize(out.len() + size as usize, 0);
        out
    }

    #[test]
    fn the_duration_is_the_frames_over_the_rate() {
        let m = measure(&wav(16_000, 1, 16, 32_000)).unwrap();
        assert_eq!(m.duration_ms, 2000);
        assert_eq!(m.billed_seconds(), 2);
        // Stereo 48 kHz 24-bit: the channels do not double the time.
        assert_eq!(
            measure(&wav(48_000, 2, 24, 48_000)).unwrap().duration_ms,
            1000
        );
    }

    #[test]
    fn the_seconds_billed_are_rounded_up_and_never_below_one() {
        let m = measure(&wav(16_000, 1, 16, 16_001)).unwrap();
        assert_eq!((m.duration_ms, m.billed_seconds()), (1001, 2));
        let short = measure(&wav(16_000, 1, 16, 16)).unwrap();
        assert_eq!((short.duration_ms, short.billed_seconds()), (1, 1));
    }

    #[test]
    fn a_data_size_past_the_end_of_the_file_counts_only_the_bytes_there() {
        let mut file = wav(16_000, 1, 16, 16_000);
        let at = file.len() - 32_000 - 4;
        file[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(measure(&file).unwrap().duration_ms, 1000);
        // A size larger than the file, but not the streaming marker, is cut to the file as well.
        file[at..at + 4].copy_from_slice(&(10_000_000_u32).to_le_bytes());
        assert_eq!(measure(&file).unwrap().duration_ms, 1000);
        // A file cut in the middle is the shorter audio.
        file.truncate(file.len() - 16_000);
        assert_eq!(measure(&file).unwrap().duration_ms, 500);
    }

    #[test]
    fn the_header_cannot_claim_a_length_the_bytes_do_not_have() {
        // The byte rate is the header's own claim: ignored. A frame size that disagrees with the channels is refused.
        let mut file = wav(16_000, 1, 16, 16_000);
        file[28..32].copy_from_slice(&1_u32.to_le_bytes());
        assert_eq!(measure(&file).unwrap().duration_ms, 1000);
        file[32..34].copy_from_slice(&1_u16.to_le_bytes());
        assert_eq!(measure(&file), Err(Unmeasurable::Damaged));
    }

    #[test]
    fn a_chunk_before_data_is_skipped_and_pads_to_an_even_size() {
        let plain = wav(8000, 1, 16, 8000);
        let mut file = plain[..36].to_vec();
        file.extend_from_slice(b"LIST");
        file.extend_from_slice(&3_u32.to_le_bytes());
        file.extend_from_slice(&[1, 2, 3, 0]);
        file.extend_from_slice(&plain[36..]);
        assert_eq!(measure(&file).unwrap().duration_ms, 1000);
    }

    #[test]
    fn what_is_not_pcm_wav_is_refused_with_a_reason() {
        assert_eq!(measure(b"OggS\0\x02"), Err(Unmeasurable::NotWav));
        assert_eq!(measure(b""), Err(Unmeasurable::NotWav));
        let mut mp3_in_wav = wav(16_000, 1, 16, 100);
        mp3_in_wav[20..22].copy_from_slice(&0x55_u16.to_le_bytes());
        assert_eq!(measure(&mp3_in_wav), Err(Unmeasurable::Compressed));
        assert_eq!(measure(&wav(16_000, 1, 16, 0)), Err(Unmeasurable::Empty));
        assert_eq!(measure(&wav(0, 1, 16, 10)), Err(Unmeasurable::Damaged));
        assert_eq!(measure(&wav(16_000, 0, 16, 10)), Err(Unmeasurable::Damaged));
        let mut header_only = wav(16_000, 1, 16, 10);
        header_only.truncate(30);
        assert_eq!(measure(&header_only), Err(Unmeasurable::Damaged));
    }

    #[test]
    fn raw_pcm_has_a_length_and_a_wav_form() {
        assert_eq!(pcm_duration_ms(&[0; 32_000]), 1000);
        assert_eq!(pcm_duration_ms(&[0; 3]), 1);
        let pcm = vec![7_u8; 64_000];
        let file = wav_of_pcm(&pcm);
        assert_eq!(file.len(), 44 + pcm.len());
        assert_eq!(measure(&file).unwrap().duration_ms, 2000);
    }
}

//! Images toward an upstream (ADR-AG-0009, the owner's row 670): the formats a provider does not take are converted to PNG
//! before the call leaves, in pure Rust (the `image` crate, 0.25.10, *verified* 2026-12-06 on crates.io).
//!
//! [`ImageKind`] is the closed list of the formats the gateway reads: PNG, JPEG, GIF and WebP. [`ImageFormats`] is the set an
//! upstream takes. Each upstream wire has its own default ([`accepted_by`]), each fact with its source below; a provider's
//! `imageFormats` setting overrides it. A format an upstream takes is never touched. One it does not take is decoded and
//! written as PNG: for a GIF, the first frame (an animation is not kept).
//!
//! The work is bounded, because the bytes come from a person:
//!
//! - **Size:** at most [`crate::files::MAX_FILE_BYTES`] (10 MiB) in.
//! - **Pixels:** at most [`MAX_PIXELS`] (16 million), read from the header before anything is decoded, and the decoder's own
//!   allocation limit is [`MAX_ALLOC`]. A 4096 by 4096 image is 64 MiB as RGBA.
//! - **Time:** [`CONVERT_TIMEOUT`] of wall clock, on a blocking thread, and two conversions at once per replica; a call that
//!   cannot start one in [`CONVERT_TIMEOUT`] is [`ConvertError::Busy`]. A blocking thread cannot be cancelled: after the
//!   timeout the caller is refused at once, and the thread ends when the bounded decode does.
//!
//! Nothing here logs bytes or a name.

use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use image::{DynamicImage, ImageDecoder as _, ImageFormat, ImageReader, Limits};
use tokio::sync::Semaphore;

use crate::provider::UpstreamWire;

/// The most pixels an image to convert may have.
pub const MAX_PIXELS: u64 = 16 * 1024 * 1024;
/// The decoder's allocation limit: room for a [`MAX_PIXELS`] image as 8-bit RGBA, and a little more.
pub const MAX_ALLOC: u64 = 96 * 1024 * 1024;
/// The wall clock of one conversion, and how long a call waits for a free slot.
pub const CONVERT_TIMEOUT: Duration = Duration::from_secs(10);
/// How many conversions run at once on a replica.
pub const CONCURRENCY: usize = 2;

/// The image formats the gateway reads. Closed: a new one must fail to compile where it is matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImageKind {
    /// `image/png`.
    Png,
    /// `image/jpeg`.
    Jpeg,
    /// `image/gif`.
    Gif,
    /// `image/webp`.
    Webp,
}

impl ImageKind {
    /// Every kind.
    pub const ALL: [ImageKind; 4] = [
        ImageKind::Png,
        ImageKind::Jpeg,
        ImageKind::Gif,
        ImageKind::Webp,
    ];

    /// The media type.
    #[must_use]
    pub const fn media_type(self) -> &'static str {
        match self {
            ImageKind::Png => "image/png",
            ImageKind::Jpeg => "image/jpeg",
            ImageKind::Gif => "image/gif",
            ImageKind::Webp => "image/webp",
        }
    }

    /// The kind of a media type (`image/jpg` is read as JPEG, which some clients write), or `None`.
    #[must_use]
    pub fn from_media_type(media_type: &str) -> Option<ImageKind> {
        match media_type.trim().to_ascii_lowercase().as_str() {
            "image/png" => Some(ImageKind::Png),
            "image/jpeg" | "image/jpg" => Some(ImageKind::Jpeg),
            "image/gif" => Some(ImageKind::Gif),
            "image/webp" => Some(ImageKind::Webp),
            _ => None,
        }
    }

    /// The kind the bytes are, read from their first bytes.
    #[must_use]
    pub fn sniff(bytes: &[u8]) -> Option<ImageKind> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(ImageKind::Png)
        } else if bytes.starts_with(b"\xff\xd8\xff") {
            Some(ImageKind::Jpeg)
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some(ImageKind::Gif)
        } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
            Some(ImageKind::Webp)
        } else {
            None
        }
    }

    const fn format(self) -> ImageFormat {
        match self {
            ImageKind::Png => ImageFormat::Png,
            ImageKind::Jpeg => ImageFormat::Jpeg,
            ImageKind::Gif => ImageFormat::Gif,
            ImageKind::Webp => ImageFormat::WebP,
        }
    }

    const fn bit(self) -> u8 {
        match self {
            ImageKind::Png => 1,
            ImageKind::Jpeg => 2,
            ImageKind::Gif => 4,
            ImageKind::Webp => 8,
        }
    }
}

/// The set of formats an upstream takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageFormats(u8);

impl ImageFormats {
    /// All four: nothing is converted.
    pub const ALL: ImageFormats = ImageFormats(15);

    /// The set of these kinds.
    #[must_use]
    pub fn of(kinds: &[ImageKind]) -> ImageFormats {
        ImageFormats(kinds.iter().fold(0, |bits, kind| bits | kind.bit()))
    }

    /// Whether `kind` is in the set.
    #[must_use]
    pub const fn takes(self, kind: ImageKind) -> bool {
        self.0 & kind.bit() != 0
    }
}

/// What each upstream wire takes, by its provider's documentation. A wire not named is not converted for: *unverified*, so
/// nothing is assumed, and `providers[].imageFormats` sets it.
///
/// - DeepInfra: JPG, PNG and WebP, not GIF (*verified* 2026-12-06, <https://docs.deepinfra.com/chat/vision.md>).
/// - Gemini: PNG, JPEG, WebP, HEIC and HEIF, not GIF (*verified* 2026-12-06,
///   <https://ai.google.dev/gemini-api/docs/image-understanding>). HEIC and HEIF are not read here, so they pass untouched.
/// - Anthropic Messages: JPEG, PNG, GIF and WebP (*verified* 2026-12-06,
///   <https://platform.claude.com/docs/en/build-with-claude/vision>). Bedrock and Vertex AI carry the same body: *unverified*
///   there, and nothing is converted.
/// - Mistral: PNG, JPEG, WebP and a GIF of one frame (*verified* 2026-12-06, <https://docs.mistral.ai/capabilities/vision>).
///   An animation is not converted here, so it is the provider's to refuse.
#[must_use]
pub const fn accepted_by(wire: UpstreamWire) -> ImageFormats {
    match wire {
        UpstreamWire::DeepInfra | UpstreamWire::GeminiGenerateContent => {
            ImageFormats(ImageKind::Png.bit() | ImageKind::Jpeg.bit() | ImageKind::Webp.bit())
        }
        UpstreamWire::Responses
        | UpstreamWire::ChatCompletions
        | UpstreamWire::OpenRouter
        | UpstreamWire::Fireworks
        | UpstreamWire::Together
        | UpstreamWire::Mistral
        | UpstreamWire::AnthropicMessages
        | UpstreamWire::AnthropicBedrock
        | UpstreamWire::AnthropicVertex
        // A speech provider reads no image: the value is never asked for.
        | UpstreamWire::OpenaiTranscriptions
        | UpstreamWire::WhisperCpp
        | UpstreamWire::OpenaiSpeech => ImageFormats::ALL,
    }
}

/// Why an image was not converted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConvertError {
    /// The bytes are not a readable image of the kind they say, or the decoder refused them.
    #[error("the image could not be read")]
    Unreadable,
    /// The image has more than [`MAX_PIXELS`] pixels.
    #[error("the image has too many pixels")]
    TooManyPixels,
    /// The conversion took longer than [`CONVERT_TIMEOUT`].
    #[error("converting the image took too long")]
    TimedOut,
    /// Too many conversions are running; try again soon.
    #[error("too many images are being converted")]
    Busy,
}

/// A converted image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Converted {
    /// The bytes.
    pub bytes: Bytes,
    /// What they are now.
    pub kind: ImageKind,
}

/// Converts the images an upstream does not take, within the module's limits.
#[derive(Clone, Debug)]
pub struct Converter {
    gate: Arc<Semaphore>,
}

impl Default for Converter {
    fn default() -> Self {
        Converter {
            gate: Arc::new(Semaphore::new(CONCURRENCY)),
        }
    }
}

impl Converter {
    /// `bytes`, which are `kind`, as something `accepted` takes: unchanged when `accepted` takes `kind`, else PNG.
    ///
    /// # Errors
    /// [`ConvertError`], for an image that is not readable, is too large in pixels, or took too long.
    pub async fn to_accepted(
        &self,
        bytes: Bytes,
        kind: ImageKind,
        accepted: ImageFormats,
    ) -> Result<Converted, ConvertError> {
        if accepted.takes(kind) {
            return Ok(Converted { bytes, kind });
        }
        let permit = tokio::time::timeout(CONVERT_TIMEOUT, Arc::clone(&self.gate).acquire_owned())
            .await
            .map_err(|_| ConvertError::Busy)?
            .map_err(|_| ConvertError::Busy)?;
        let work = tokio::task::spawn_blocking(move || {
            // The slot is held until the blocking thread ends, even when the caller has given up.
            let _permit = permit;
            to_png(&bytes, kind)
        });
        match tokio::time::timeout(CONVERT_TIMEOUT, work).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ConvertError::Unreadable),
            Err(_) => Err(ConvertError::TimedOut),
        }
    }
}

/// Decode `bytes` (of `kind`) within the limits and write PNG. Blocking.
fn to_png(bytes: &[u8], kind: ImageKind) -> Result<Converted, ConvertError> {
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_ALLOC);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), kind.format());
    reader.limits(limits);
    let decoder = reader
        .into_decoder()
        .map_err(|_| ConvertError::Unreadable)?;
    // The header's size, before a pixel is decoded.
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(ConvertError::TooManyPixels);
    }
    let image = DynamicImage::from_decoder(decoder).map_err(|_| ConvertError::Unreadable)?;
    let mut out = Cursor::new(Vec::new());
    image
        .write_to(&mut out, ImageFormat::Png)
        .map_err(|_| ConvertError::Unreadable)?;
    Ok(Converted {
        bytes: Bytes::from(out.into_inner()),
        kind: ImageKind::Png,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 2 by 1 GIF of two pixels, made by the encoder under test's own crate.
    fn gif() -> Bytes {
        let mut out = Cursor::new(Vec::new());
        let mut image = image::RgbaImage::new(2, 1);
        image.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        image.put_pixel(1, 0, image::Rgba([0, 0, 255, 255]));
        DynamicImage::ImageRgba8(image)
            .write_to(&mut out, ImageFormat::Gif)
            .unwrap();
        Bytes::from(out.into_inner())
    }

    fn png_of(width: u32, height: u32) -> Bytes {
        let mut out = Cursor::new(Vec::new());
        DynamicImage::new_luma8(width, height)
            .write_to(&mut out, ImageFormat::Png)
            .unwrap();
        Bytes::from(out.into_inner())
    }

    #[test]
    fn kinds_are_read_from_the_bytes_and_the_media_type() {
        assert_eq!(ImageKind::sniff(&gif()), Some(ImageKind::Gif));
        assert_eq!(ImageKind::sniff(&png_of(1, 1)), Some(ImageKind::Png));
        assert_eq!(ImageKind::sniff(b"\xff\xd8\xff\xe0"), Some(ImageKind::Jpeg));
        assert_eq!(
            ImageKind::sniff(b"RIFF\0\0\0\0WEBPVP8 "),
            Some(ImageKind::Webp)
        );
        assert_eq!(ImageKind::sniff(b"II*\x00"), None);
        assert_eq!(ImageKind::sniff(b"<svg/>"), None);
        assert_eq!(
            ImageKind::from_media_type("Image/JPG"),
            Some(ImageKind::Jpeg)
        );
        assert_eq!(ImageKind::from_media_type("image/svg+xml"), None);
        for kind in ImageKind::ALL {
            assert_eq!(ImageKind::from_media_type(kind.media_type()), Some(kind));
        }
    }

    #[test]
    fn what_each_wire_takes() {
        let deepinfra = accepted_by(UpstreamWire::DeepInfra);
        assert!(deepinfra.takes(ImageKind::Png) && deepinfra.takes(ImageKind::Jpeg));
        assert!(deepinfra.takes(ImageKind::Webp) && !deepinfra.takes(ImageKind::Gif));
        assert_eq!(accepted_by(UpstreamWire::GeminiGenerateContent), deepinfra);
        assert_eq!(
            accepted_by(UpstreamWire::AnthropicMessages),
            ImageFormats::ALL
        );
        assert_eq!(accepted_by(UpstreamWire::Responses), ImageFormats::ALL);
    }

    #[tokio::test]
    async fn a_gif_becomes_a_png_for_an_upstream_that_does_not_take_it() {
        let converter = Converter::default();
        let accepted = accepted_by(UpstreamWire::DeepInfra);
        let out = converter
            .to_accepted(gif(), ImageKind::Gif, accepted)
            .await
            .unwrap();
        assert_eq!(out.kind, ImageKind::Png);
        assert_eq!(ImageKind::sniff(&out.bytes), Some(ImageKind::Png));
        let back = image::load_from_memory(&out.bytes).unwrap().to_rgba8();
        assert_eq!((back.width(), back.height()), (2, 1));
        assert_eq!(back.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(back.get_pixel(1, 0).0, [0, 0, 255, 255]);
    }

    #[tokio::test]
    async fn a_format_the_upstream_takes_is_not_touched() {
        let converter = Converter::default();
        let original = gif();
        let out = converter
            .to_accepted(original.clone(), ImageKind::Gif, ImageFormats::ALL)
            .await
            .unwrap();
        assert_eq!(
            out,
            Converted {
                bytes: original,
                kind: ImageKind::Gif
            }
        );
    }

    #[tokio::test]
    async fn a_hostile_image_is_refused_not_decoded() {
        let converter = Converter::default();
        let accepted = ImageFormats::of(&[ImageKind::Jpeg]);
        // Not an image at all, under a GIF's magic.
        assert_eq!(
            converter
                .to_accepted(
                    Bytes::from_static(b"GIF89a\x01\x00"),
                    ImageKind::Gif,
                    accepted
                )
                .await,
            Err(ConvertError::Unreadable)
        );
        // A PNG that says it is 20000 by 20000: refused from its header, before a pixel is made.
        let huge = png_of(20_000, 1);
        let huge_header = {
            // Rewrite the IHDR's height: the header is what the limit reads. The CRC is wrong on purpose; the size is
            // judged before the decoder checks it, or the decoder refuses it: either way nothing is allocated.
            let mut bytes = huge.to_vec();
            bytes[20..24].copy_from_slice(&20_000u32.to_be_bytes());
            Bytes::from(bytes)
        };
        let refused = converter
            .to_accepted(huge_header, ImageKind::Png, accepted)
            .await;
        assert!(
            matches!(
                refused,
                Err(ConvertError::TooManyPixels | ConvertError::Unreadable)
            ),
            "{refused:?}"
        );
        // 4097 by 4096 is over the 16 million pixels, with a valid header.
        let over = png_of(4097, 4096);
        assert_eq!(
            converter.to_accepted(over, ImageKind::Png, accepted).await,
            Err(ConvertError::TooManyPixels)
        );
    }
}

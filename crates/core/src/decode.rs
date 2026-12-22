//! Images from outside decoded in a process of their own (`--decode-image`, `--show-image`) that
//! confines itself before it reads a byte; its answer is untrusted like the image, and checked.

use std::io::Cursor;
use std::num::NonZeroU32;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use serde::{Deserialize, Serialize};

use crate::external::wire::MediaType;

#[cfg(not(target_arch = "wasm32"))]
mod helper;
#[cfg(not(target_arch = "wasm32"))]
pub use helper::{Error, decode, run, show, show_large};

/// The most bytes taken to decode.
pub const MAX_INPUT_BYTES: usize = 32 * 1024 * 1024;
/// Longest base64 text that can decode to [`MAX_INPUT_BYTES`]. Checked before decoding base64 so
/// oversized strings never allocate.
pub const MAX_BASE64_BYTES: usize = MAX_INPUT_BYTES.div_ceil(3) * 4;
/// Quality used when a pasted image is encoded as JPEG (higher than the `image` crate's default
/// 75 so screenshots stay sharp).
const JPEG_QUALITY: u8 = 88;
/// The longest side decoded: Anthropic's vision docs, "The maximum dimensions for each image
/// are 8000x8000 px". Larger is refused from its header, before its pixels are allocated.
const MAX_SIDE_PX: u32 = 8000;
/// The most memory decoding allocates. In a process of its own, the confined helper, which
/// only dies if a crafted image takes more; the Android app decodes in itself, which a phone
/// would stop for that, so its images are bounded tighter there (an 8000×3000 photo still
/// decodes, an 8000×8000 one is refused).
#[cfg(not(target_os = "android"))]
const MAX_DECODE_BYTES: u64 = 512 * 1024 * 1024;
#[cfg(target_os = "android")]
const MAX_DECODE_BYTES: u64 = 96 * 1024 * 1024;
/// What the current models take at most; larger is scaled down to fit both. Anthropic's vision
/// docs: "High-resolution | Claude 4.7 and later models | 2,576 px | 4,784" (long edge, visual
/// tokens), "Images larger than either limit are downscaled before processing", and an image
/// "costs `⌈width / 28⌉ × ⌈height / 28⌉` visual tokens".
const SENT_LONG_EDGE_PX: u32 = 2576;
const SENT_VISUAL_TOKENS: u32 = 4784;
const VISUAL_TOKEN_PX: u32 = 28;
/// The most an image sent may weigh: base64 makes 4 of every 3 bytes, and Anthropic's vision
/// docs say "5 MB (base64-encoded) on Amazon Bedrock" (10 MB on the Claude API).
const MAX_SENT_BYTES: usize = 5 * 1000 * 1000 / 4 * 3;
/// The longest side of the thumbnail shown in the composer.
pub const THUMBNAIL_SIDE_PX: u32 = 192;
/// The longest side of an image shown in the conversation: twice the 480 px it takes there at
/// most, for a display scaled 2×.
pub const SHOWN_SIDE_PX: u32 = 960;
/// The longest side of an image enlarged in the lightbox, decoded on demand and dropped on close.
pub const LIGHTBOX_SIDE_PX: u32 = 2560;
/// The most the helper may answer when asked to show inline.
const MAX_SHOWN_ANSWER_BYTES: usize = 4 * (SHOWN_SIDE_PX as usize).pow(2) + 1024;
/// The most the helper may answer when asked to show enlarged in the lightbox.
const MAX_LIGHTBOX_ANSWER_BYTES: usize = 4 * (LIGHTBOX_SIDE_PX as usize).pow(2) + 1024;
/// The most the helper may answer, and so the most a pasted image comes to in the window.
pub const MAX_ANSWER_BYTES: usize = MAX_SENT_BYTES + 1024 * 1024;

/// The image formats read, as a clipboard offers them: Anthropic's vision docs, "Claude
/// supports JPEG, PNG, GIF, and WebP".
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::EnumString, strum::AsRefStr)]
pub enum Format {
    #[strum(serialize = "image/png")]
    Png,
    #[strum(serialize = "image/jpeg")]
    Jpeg,
    #[strum(serialize = "image/gif")]
    Gif,
    #[strum(serialize = "image/webp")]
    WebP,
}

/// What the helper is asked to make of an image, by the argument it is started with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::EnumString, strum::AsRefStr)]
pub enum Job {
    /// To send: encoded again for Claude, with a thumbnail for the composer ([`Decoded`]).
    #[strum(serialize = "--decode-image")]
    Send,
    /// To show in the conversation: pixels, at most [`SHOWN_SIDE_PX`] on a side ([`Shown`]).
    #[strum(serialize = "--show-image")]
    Show,
    /// To show enlarged in the lightbox: pixels, at most [`LIGHTBOX_SIDE_PX`] on a side ([`Shown`]).
    #[strum(serialize = "--show-image-large")]
    ShowLarge,
}

/// What the helper answers when asked to send.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Decoded {
    Image(Picture),
    Refused(Refusal),
}

/// What the helper answers when asked to show.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Shown {
    Image(Pixels),
    Refused(Refusal),
}

/// An image to send, and its thumbnail to show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Picture {
    pub media_type: MediaType,
    pub bytes: Vec<u8>,
    pub width_px: u32,
    pub height_px: u32,
    pub thumbnail: Pixels,
}

/// Why encoded image input was refused before decoding.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InputError {
    #[error("more than {MAX_INPUT_BYTES} bytes")]
    TooManyBytes,
    #[error("its bytes aren't base64: {0}")]
    NotBase64(#[from] base64::DecodeError),
}

/// Encoded image bytes guaranteed to be at most [`MAX_INPUT_BYTES`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedImageBytes(Vec<u8>);

impl BoundedImageBytes {
    /// Checks `bytes` is at most [`MAX_INPUT_BYTES`] before holding it.
    ///
    /// # Errors
    ///
    /// Returns [`Refusal::TooManyBytes`] if `bytes` exceeds [`MAX_INPUT_BYTES`].
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, Refusal> {
        if bytes.len() > MAX_INPUT_BYTES {
            return Err(Refusal::TooManyBytes);
        }
        Ok(Self(bytes))
    }

    /// Checks `text`'s length against [`MAX_BASE64_BYTES`] before decoding base64 into bounded
    /// bytes.
    ///
    /// # Errors
    ///
    /// Returns [`InputError::TooManyBytes`] if the encoded or decoded bytes exceed the limit, or
    /// [`InputError::NotBase64`] if `text` is not valid base64.
    pub fn from_base64(text: &str) -> Result<Self, InputError> {
        if text.len() > MAX_BASE64_BYTES {
            return Err(InputError::TooManyBytes);
        }
        let bytes = BASE64.decode(text)?;
        if bytes.len() > MAX_INPUT_BYTES {
            return Err(InputError::TooManyBytes);
        }
        Ok(Self(bytes))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Why a raw pixel buffer could not form a valid [`Pixels`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("its pixels don't add up")]
pub struct InvalidPixels;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPixels {
    width_px: u32,
    height_px: u32,
    rgba: Vec<u8>,
}

/// Validated RGBA pixels, four bytes each (red, green, blue, alpha), row by row.
///
/// Dimensions are guaranteed to lie in `1..=MAX_SIDE_PX` and `rgba.len()` is guaranteed to equal
/// `width_px * height_px * 4` without overflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Pixels {
    width_px: NonZeroU32,
    height_px: NonZeroU32,
    rgba: Vec<u8>,
}

impl<'de> Deserialize<'de> for Pixels {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawPixels::deserialize(deserializer)?;
        Self::try_new(raw.width_px, raw.height_px, raw.rgba).map_err(serde::de::Error::custom)
    }
}

impl Pixels {
    /// Builds validated [`Pixels`], refusing zero or oversized dimensions or a mismatched buffer.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidPixels`] if either side is zero or exceeds [`MAX_SIDE_PX`], or if
    /// `rgba.len() != width_px * height_px * 4`.
    pub fn try_new(width_px: u32, height_px: u32, rgba: Vec<u8>) -> Result<Self, InvalidPixels> {
        let Some(width_px) = NonZeroU32::new(width_px).filter(|w| w.get() <= MAX_SIDE_PX) else {
            return Err(InvalidPixels);
        };
        let Some(height_px) = NonZeroU32::new(height_px).filter(|h| h.get() <= MAX_SIDE_PX) else {
            return Err(InvalidPixels);
        };
        let expected = usize::try_from(width_px.get())
            .ok()
            .and_then(|w| {
                usize::try_from(height_px.get())
                    .ok()
                    .and_then(|h| w.checked_mul(h))
            })
            .and_then(|pixels| pixels.checked_mul(4));
        if expected != Some(rgba.len()) {
            return Err(InvalidPixels);
        }
        Ok(Self {
            width_px,
            height_px,
            rgba,
        })
    }

    pub fn width_px(&self) -> u32 {
        self.width_px.get()
    }

    pub fn height_px(&self) -> u32 {
        self.height_px.get()
    }

    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    pub fn byte_len(&self) -> usize {
        self.rgba.len()
    }
}

/// Why the helper wouldn't make an image of what it was given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum Refusal {
    #[error("more than {MAX_INPUT_BYTES} bytes")]
    TooManyBytes,
    #[error("not a PNG, JPEG, GIF or WebP image")]
    UnknownFormat,
    #[error("larger than {MAX_SIDE_PX}×{MAX_SIDE_PX} pixels, or more than decoding may take")]
    TooLarge,
    #[error("the image doesn't decode: {0}")]
    Undecodable(String),
    #[error("couldn't encode the image again: {0}")]
    Unencodable(String),
    #[error("more than {MAX_SENT_BYTES} bytes, even as a JPEG")]
    TooHeavy,
}

/// Decodes an image's bytes as the helper does; it runs in the helper and in tests.
fn decoded(bytes: &[u8], max_side_px: u32) -> Result<Picture, Refusal> {
    let (image, came_as) = read(bytes, max_side_px)?;
    let (width_px, height_px) = sent_size(image.width(), image.height());
    let sent = if (width_px, height_px) == (image.width(), image.height()) {
        image
    } else {
        image.resize_exact(width_px, height_px, FilterType::Lanczos3)
    };
    let thumbnail = sent
        .thumbnail(THUMBNAIL_SIDE_PX, THUMBNAIL_SIDE_PX)
        .to_rgba8();
    let (media_type, bytes) = encoded(&sent, came_as)?;
    let thumbnail = Pixels::try_new(thumbnail.width(), thumbnail.height(), thumbnail.into_raw())
        .map_err(|InvalidPixels| Refusal::TooLarge)?;
    Ok(Picture {
        media_type,
        bytes,
        width_px,
        height_px,
        thumbnail,
    })
}

/// Makes an image to send of its bytes, in the page, which is to it what the helper is on
/// Linux.
///
/// # Errors
///
/// Refuses an image too large, not a PNG, JPEG, GIF or WebP, or that doesn't decode.
pub fn to_send(bytes: &[u8]) -> Result<Picture, Refusal> {
    let bounded = BoundedImageBytes::from_bytes(bytes.to_vec())?;
    decoded(bounded.as_bytes(), MAX_SIDE_PX)
}

/// Decodes bounded image bytes to show inline, scaled down to fit [`SHOWN_SIDE_PX`] with
/// Lanczos3 resampling.
///
/// # Errors
///
/// Refuses an image that is too large, an unknown format, or undecodable.
pub fn shown(bytes: &BoundedImageBytes) -> Result<Pixels, Refusal> {
    shown_at(bytes, SHOWN_SIDE_PX)
}

/// Decodes bounded image bytes to show enlarged in the lightbox, scaled down to fit
/// [`LIGHTBOX_SIDE_PX`] with Lanczos3 resampling.
///
/// # Errors
///
/// Refuses an image that is too large, an unknown format, or undecodable.
pub fn shown_large(bytes: &BoundedImageBytes) -> Result<Pixels, Refusal> {
    shown_at(bytes, LIGHTBOX_SIDE_PX)
}

/// Decodes bounded image bytes scaled down to fit `max_side_px` on its longest side.
fn shown_at(bytes: &BoundedImageBytes, max_side_px: u32) -> Result<Pixels, Refusal> {
    let (image, _came_as) = read(bytes.as_bytes(), MAX_SIDE_PX)?;
    let image = if image.width().max(image.height()) > max_side_px {
        image.resize(max_side_px, max_side_px, FilterType::Lanczos3)
    } else {
        image
    };
    let rgba = image.to_rgba8();
    Pixels::try_new(rgba.width(), rgba.height(), rgba.into_raw())
        .map_err(|InvalidPixels| Refusal::TooLarge)
}

/// Reads an image from its bytes, within the limits on its size and on what decoding takes,
/// and returns it with how it is to be sent. A GIF or WebP goes as a PNG, which keeps its
/// pixels; of an animation, decoding gives the first frame.
fn read(bytes: &[u8], max_side_px: u32) -> Result<(DynamicImage, MediaType), Refusal> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| Refusal::Undecodable(error.to_string()))?;
    let came_as = match reader.format() {
        Some(ImageFormat::Png | ImageFormat::Gif | ImageFormat::WebP) => MediaType::Png,
        Some(ImageFormat::Jpeg) => MediaType::Jpeg,
        Some(_) | None => return Err(Refusal::UnknownFormat),
    };
    let mut limits = Limits::default();
    limits.max_image_width = Some(max_side_px);
    limits.max_image_height = Some(max_side_px);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);
    let image = reader.decode().map_err(|error| match error {
        image::ImageError::Limits(_) => Refusal::TooLarge,
        other @ (image::ImageError::Decoding(_)
        | image::ImageError::Encoding(_)
        | image::ImageError::Parameter(_)
        | image::ImageError::Unsupported(_)
        | image::ImageError::IoError(_)) => Refusal::Undecodable(other.to_string()),
    })?;
    Ok((image, came_as))
}

/// Encodes the image as it came, so that a PNG stays exact; one too heavy that way goes as a
/// JPEG.
fn encoded(image: &DynamicImage, came_as: MediaType) -> Result<(MediaType, Vec<u8>), Refusal> {
    let mut tries = vec![came_as];
    if came_as == MediaType::Png {
        tries.push(MediaType::Jpeg);
    }
    for media_type in tries {
        let mut bytes = Cursor::new(Vec::new());
        let written = match media_type {
            MediaType::Png => image.write_to(&mut bytes, ImageFormat::Png),
            // JPEG has no alpha.
            MediaType::Jpeg => {
                let rgb = image.to_rgb8();
                JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY).encode_image(&rgb)
            }
        };
        written.map_err(|error| Refusal::Unencodable(error.to_string()))?;
        let bytes = bytes.into_inner();
        if bytes.len() <= MAX_SENT_BYTES {
            return Ok((media_type, bytes));
        }
    }
    Err(Refusal::TooHeavy)
}

/// Returns the largest size within the current models' limits, keeping the aspect.
fn sent_size(width_px: u32, height_px: u32) -> (u32, u32) {
    let tokens = |width: u32, height: u32| {
        width.div_ceil(VISUAL_TOKEN_PX) * height.div_ceil(VISUAL_TOKEN_PX)
    };
    let long = width_px.max(height_px);
    if long <= SENT_LONG_EDGE_PX && tokens(width_px, height_px) <= SENT_VISUAL_TOKENS {
        return (width_px, height_px);
    }
    let scaled = |numerator: u64, denominator: u64| {
        let side = |side_px: u32| {
            let side = u64::from(side_px) * numerator / denominator;
            u32::try_from(side).unwrap_or(u32::MAX).max(1)
        };
        (side(width_px), side(height_px))
    };
    // The long edge first, then smaller steps while the tokens don't fit.
    let mut numerator = u64::from(SENT_LONG_EDGE_PX.min(long));
    let denominator = u64::from(long);
    let mut size = scaled(numerator, denominator);
    while tokens(size.0, size.1) > SENT_VISUAL_TOKENS && numerator > 1 {
        numerator -= 1;
        size = scaled(numerator, denominator);
    }
    size
}

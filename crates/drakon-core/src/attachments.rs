//! Budgets for user-attached images, separate from file previews and model tool output.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use serde_json::{Map, Value};

use crate::{CoreError, Result};

/// The largest attachment accepted at all.
pub const INPUT_MAX: u64 = 20_000_000;
/// How many images one message may carry.
pub const IMAGES_MAX: usize = 8;
/// Eight base64 attachments must still fit in the 64 MB message envelope, with room for text.
pub const OUTPUT_MAX: usize = 4_000_000;
pub const OUTPUT_MIN: usize = 1024;
/// Where a session freezes the images its transcript carries.
pub const IMAGE_DIRECTORY: &str = "image-blobs";
/// The largest decoded image accepted, in pixels.
pub const MAX_PIXELS: u64 = 40_000_000;
/// The longest side an oversized image is reduced to before re-encoding.
const THUMBNAIL_SIDE: u32 = 4096;

/// A session may need a smaller copy for its model or gateway.
pub fn budget(cfg: &Map<String, Value>) -> usize {
    match cfg.get("image_max_bytes").and_then(Value::as_i64) {
        Some(limit) if limit > 0 => (limit as usize).min(OUTPUT_MAX),
        _ => OUTPUT_MAX,
    }
}

/// Sniffed from the leading bytes, or `""` when the payload is not a supported image. The extension is not evidence: a
/// `.png` that is an HTML error page, a truncated download or a placeholder would be rejected by the API for the whole
/// request.
pub fn image_mime(data: &[u8]) -> &'static str {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png";
    }
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        return "image/jpeg";
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return "image/gif";
    }
    if data.starts_with(b"RIFF") && data.len() >= 12 && &data[8..12] == b"WEBP" {
        return "image/webp";
    }
    ""
}

/// Read at most one byte over the input limit, so a huge file is refused without being loaded.
pub fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut data = Vec::new();
    file.take(INPUT_MAX + 1).read_to_end(&mut data)?;
    Ok(data)
}

fn format_of(mime: &str) -> Option<ImageFormat> {
    match mime {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/gif" => Some(ImageFormat::Gif),
        "image/webp" => Some(ImageFormat::WebP),
        _ => None,
    }
}

/// `PIL.Image.thumbnail((side, side))`: keep the aspect ratio, never enlarge, keeping the longer side at *side* with
/// the shorter one rounded to the nearest pixel count that preserves the ratio.
fn thumbnail(img: DynamicImage, side: u32) -> DynamicImage {
    let (w, h) = (img.width(), img.height());
    if w <= side && h <= side {
        return img;
    }
    let aspect = w as f64 / h as f64;
    let (x, y) = (side as f64, side as f64);
    let (x, y) = if x / y >= aspect {
        let y = y.floor();
        let rounded = (y * aspect).round().max(1.0);
        (rounded, y)
    } else {
        let x = x.floor();
        let rounded = (x / aspect).round().max(1.0);
        (x, rounded)
    };
    img.resize_exact(
        x.max(1.0) as u32,
        y.max(1.0) as u32,
        image::imageops::FilterType::Lanczos3,
    )
}

fn encode(img: &DynamicImage, jpeg: bool) -> std::io::Result<Vec<u8>> {
    let mut out = std::io::Cursor::new(Vec::new());
    if jpeg {
        let owned;
        let rgb = match img.as_rgb8() {
            Some(rgb) => rgb,
            None => {
                owned = img.to_rgb8();
                &owned
            }
        };
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90);
        encoder
            .encode_image(rgb)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
    } else {
        let owned;
        let rgba = match img.as_rgba8() {
            Some(rgba) => rgba,
            None => {
                owned = img.to_rgba8();
                &owned
            }
        };
        rgba.write_to(&mut out, ImageFormat::Png)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
    }
    Ok(out.into_inner())
}

const TOO_MANY_PIXELS: &str = "too many pixels · limit 40 MP";

fn decode(data: &[u8], mime: &str) -> Result<DynamicImage> {
    let unreadable = || CoreError::Other("could not read this image".into());
    let format = format_of(mime).ok_or_else(unreadable)?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_PIXELS as u32);
    limits.max_image_height = Some(MAX_PIXELS as u32);
    // Bound the decoded buffer to what a 40 MP image plus decoder scratch can reasonably need.
    limits.max_alloc = Some(512 * 1024 * 1024);
    let mut reader = ImageReader::with_format(std::io::Cursor::new(data), format);
    reader.limits(limits);
    let mut decoder = match reader.into_decoder() {
        Ok(decoder) => decoder,
        Err(image::ImageError::Limits(err)) if matches!(err.kind(), image::error::LimitErrorKind::DimensionError) => {
            return Err(CoreError::Other(TOO_MANY_PIXELS.into()));
        }
        Err(_) => return Err(unreadable()),
    };
    // Refuse a decompression bomb from the header dimensions before allocating the decoded pixel buffer.
    let (width, height) = decoder.dimensions();
    if (width as u64) * (height as u64) > MAX_PIXELS {
        return Err(CoreError::Other(TOO_MANY_PIXELS.into()));
    }
    let orientation = decoder.orientation().ok();
    let mut img = DynamicImage::from_decoder(decoder).map_err(|_| unreadable())?;
    if let Some(orientation) = orientation {
        img.apply_orientation(orientation);
    }
    if (img.width() as u64) * (img.height() as u64) > MAX_PIXELS {
        return Err(CoreError::Other(TOO_MANY_PIXELS.into()));
    }
    Ok(img)
}

/// The attachment as it may be sent: unchanged when it already fits, else a smaller copy re-encoded in its own format.
/// Never re-encodes a fitting attachment.
pub fn prepare(data: &[u8], limit: usize) -> Result<Vec<u8>> {
    if data.len() as u64 > INPUT_MAX {
        return Err(CoreError::Other("too large · limit 20 MB".into()));
    }
    let mime = image_mime(data);
    if mime.is_empty() {
        return Err(CoreError::Other("not a valid image".into()));
    }
    if data.len() <= limit {
        return Ok(data.to_vec());
    }
    if limit < OUTPUT_MIN {
        return Err(CoreError::Other("too large".into()));
    }
    let jpeg = mime == "image/jpeg";
    let mut img = thumbnail(decode(data, mime)?, THUMBNAIL_SIDE);
    img = if jpeg {
        DynamicImage::ImageRgb8(img.to_rgb8())
    } else {
        DynamicImage::ImageRgba8(img.to_rgba8())
    };
    for _ in 0..8 {
        let out = encode(&img, jpeg).map_err(|_| CoreError::Other("could not read this image".into()))?;
        if out.len() <= limit {
            return Ok(out);
        }
        // Preserve small text: scale by the estimated excess area, not a fixed half each time.
        let scale = (0.9f64).min((limit as f64 / out.len() as f64).sqrt() * 0.96);
        let (w, h) = (img.width(), img.height());
        let size = (
            ((w as f64 * scale).round() as u32).max(1),
            ((h as f64 * scale).round() as u32).max(1),
        );
        img = img.resize_exact(size.0, size.1, image::imageops::FilterType::Lanczos3);
    }
    Err(CoreError::Other("too large after resizing".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, RgbaImage};
    use serde_json::json;

    fn encoded(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
        // Noise compresses badly, so the result is genuinely large.
        let mut img = RgbaImage::new(width, height);
        let mut seed: u32 = 12345;
        for (x, y, px) in img.enumerate_pixels_mut() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *px = image::Rgba([(seed >> 8) as u8, (seed >> 16) as u8, (x ^ y) as u8, 255]);
        }
        let mut out = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img).write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    #[test]
    fn thumbnail_rounds_short_side_to_nearest_pixel() {
        // 300x199 -> aspect 300/199 = 1.5075...; at side=100, 100 / aspect = 66.33 -> 66;
        // 300x200 -> aspect 1.5; at side=100, 100 / 1.5 = 66.67 -> rounds to 67 (not floored to 66).
        let img = DynamicImage::ImageRgba8(RgbaImage::new(300, 200));
        let thumb = thumbnail(img, 100);
        assert_eq!((thumb.width(), thumb.height()), (100, 67));
        let tall = DynamicImage::ImageRgba8(RgbaImage::new(200, 300));
        let thumb_tall = thumbnail(tall, 100);
        assert_eq!((thumb_tall.width(), thumb_tall.height()), (67, 100));
    }

    #[test]
    fn mime_is_sniffed_from_the_bytes() {
        assert_eq!(image_mime(&encoded(2, 2, ImageFormat::Png)), "image/png");
        assert_eq!(image_mime(&encoded(2, 2, ImageFormat::Jpeg)), "image/jpeg");
        assert_eq!(image_mime(b"GIF89a...."), "image/gif");
        assert_eq!(image_mime(b"RIFF\0\0\0\0WEBPVP8 "), "image/webp");
        assert_eq!(image_mime(b"<html>not an image</html>"), "");
        assert_eq!(image_mime(b""), "");
    }

    #[test]
    fn a_fitting_attachment_is_never_re_encoded() {
        let png = encoded(8, 8, ImageFormat::Png);
        assert_eq!(prepare(&png, OUTPUT_MAX).unwrap(), png);
    }

    #[test]
    fn oversized_png_is_resized_under_the_limit() {
        let png = encoded(400, 400, ImageFormat::Png);
        let limit = 20_000;
        assert!(png.len() > limit);
        let out = prepare(&png, limit).unwrap();
        assert!(out.len() <= limit);
        assert_eq!(image_mime(&out), "image/png");
        let img = image::load_from_memory(&out).unwrap();
        assert!(img.width() < 400);
    }

    #[test]
    fn oversized_jpeg_is_re_encoded_as_jpeg() {
        let jpeg = encoded(300, 300, ImageFormat::Jpeg);
        let limit = 5_000;
        assert!(jpeg.len() > limit);
        let out = prepare(&jpeg, limit).unwrap();
        assert!(out.len() <= limit);
        assert_eq!(image_mime(&out), "image/jpeg");
    }

    #[test]
    fn bad_inputs_are_refused_with_the_python_messages() {
        let not_image = prepare(b"hello", OUTPUT_MAX).unwrap_err().to_string();
        assert_eq!(not_image, "not a valid image");
        let png = encoded(64, 64, ImageFormat::Png);
        assert_eq!(prepare(&png, 10).unwrap_err().to_string(), "too large");
        let big = vec![0u8; (INPUT_MAX + 1) as usize];
        assert_eq!(
            prepare(&big, OUTPUT_MAX).unwrap_err().to_string(),
            "too large · limit 20 MB"
        );
        // A truncated PNG over the budget must be decoded and fails cleanly.
        let truncated = &png[..png.len() / 2];
        assert!(truncated.len() > OUTPUT_MIN);
        assert_eq!(
            prepare(truncated, truncated.len() - 1).unwrap_err().to_string(),
            "could not read this image"
        );
    }

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + data.len());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc = 0xffff_ffffu32;
        for byte in kind.iter().chain(data.iter()) {
            crc ^= *byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        out.extend_from_slice(&(!crc).to_be_bytes());
        out
    }

    /// A tiny valid PNG header announcing a huge pixel grid, padded past `OUTPUT_MIN` without carrying pixel data.
    fn png_bomb(width: u32, height: u32) -> Vec<u8> {
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        out.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
        let mut text = b"Comment\0".to_vec();
        text.extend(std::iter::repeat_n(b'A', 2048));
        out.extend_from_slice(&png_chunk(b"tEXt", &text));
        out.extend_from_slice(&png_chunk(b"IDAT", &[0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]));
        out.extend_from_slice(&png_chunk(b"IEND", &[]));
        out
    }

    #[test]
    fn a_decompression_bomb_is_refused_from_its_header() {
        let bomb = png_bomb(10_000, 10_000);
        assert!(bomb.len() < 4_000, "the header is tiny: {} bytes", bomb.len());
        assert!(bomb.len() > OUTPUT_MIN, "oversized input reaches the decoder");
        let err = prepare(&bomb, OUTPUT_MIN).unwrap_err().to_string();
        assert_eq!(err, "too many pixels · limit 40 MP");
        // A dimension past the side limit is refused with the same pixel-limit message.
        let wide = png_bomb(50_000_000, 1);
        assert_eq!(
            prepare(&wide, OUTPUT_MIN).unwrap_err().to_string(),
            "too many pixels · limit 40 MP"
        );
    }

    #[test]
    fn budget_prefers_the_sessions_smaller_limit() {
        assert_eq!(budget(&Map::new()), OUTPUT_MAX);
        assert_eq!(
            budget(json!({"image_max_bytes": 1_000_000}).as_object().unwrap()),
            1_000_000
        );
        // A larger session limit is still capped at the message envelope's budget.
        assert_eq!(
            budget(json!({"image_max_bytes": 9_000_000}).as_object().unwrap()),
            OUTPUT_MAX
        );
        assert_eq!(budget(json!({"image_max_bytes": -1}).as_object().unwrap()), OUTPUT_MAX);
    }

    #[test]
    fn read_stops_one_byte_past_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.bin");
        std::fs::write(&path, vec![7u8; 100]).unwrap();
        assert_eq!(read(&path).unwrap().len(), 100);
    }
}

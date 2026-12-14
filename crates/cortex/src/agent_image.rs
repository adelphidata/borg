//! The agent's picture: the image the web and desktop apps show beside its
//! name in place of the Borg head.
//!
//! An upload is untrusted bytes from a browser. It is checked here, never by
//! the client: the format is sniffed from the leading bytes (the filename and
//! the MIME type the browser sent are ignored), only PNG, JPEG, GIF and WebP
//! are taken, and the file is fully decoded under size and dimension limits.
//! What is stored is not the upload but a fresh PNG drawn from the decoded
//! pixels, so metadata, trailing data and anything a polyglot file carried
//! besides its pixels are gone. SVG is refused: it is a document that can
//! carry script, not a picture of pixels.
//!
//! The PNG lives in the database's `meta` table, which tools can neither read
//! nor write, so what the apps are served is only ever what this module wrote.

use std::fmt;
use std::io::Cursor;

use anyhow::Result;
use base64::Engine as _;
use image::{imageops::FilterType, ImageFormat, ImageReader, Limits};

use crate::db::Database;

/// Largest upload taken, in bytes.
pub const MAX_UPLOAD_BYTES: usize = 2 * 1024 * 1024;

/// Widest or tallest source image taken. A 2 MB file can still claim
/// enormous dimensions; the decoder refuses past this before allocating.
pub const MAX_SOURCE_DIMENSION: u32 = 4096;

/// Longest edge of the stored picture. It shows at 112 px at the most, so
/// this covers a 3x screen with room to spare and bounds what is stored.
pub const STORED_EDGE: u32 = 512;

/// Memory the decoder may allocate. A 4096 x 4096 RGBA frame is 64 MiB.
const MAX_DECODE_ALLOC: u64 = 96 * 1024 * 1024;

/// The `meta` row that holds the stored PNG, base64.
const META_KEY: &str = "agent_image_png";

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Why an upload was refused, in words the app shows as they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageRefused {
    /// Nothing was sent.
    Empty,
    /// Over [`MAX_UPLOAD_BYTES`].
    TooLarge,
    /// Not one of the accepted formats, whatever its name says.
    NotAnImage,
    /// Starts like an accepted image but does not decode.
    Damaged,
    /// Wider or taller than [`MAX_SOURCE_DIMENSION`].
    TooManyPixels,
}

impl fmt::Display for ImageRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "That file is empty. Pick a PNG, JPEG, GIF or WebP image.",
            Self::TooLarge => "That image is over 2 MB. Pick a smaller one.",
            Self::NotAnImage => "That file isn't a PNG, JPEG, GIF or WebP image.",
            Self::Damaged => "That image couldn't be read. It may be damaged.",
            Self::TooManyPixels => {
                "That image is too big. Pick one no more than 4096 pixels on a side."
            }
        })
    }
}

impl std::error::Error for ImageRefused {}

/// The accepted format `bytes` begins as, by signature alone.
fn sniff(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(PNG_SIGNATURE) {
        Some(ImageFormat::Png)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageFormat::Jpeg)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(ImageFormat::Gif)
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat::WebP)
    } else {
        None
    }
}

/// Check an upload and redraw it as the PNG to store.
///
/// CPU-bound (a full decode and a resize): callers on the async runtime run
/// it on the blocking pool.
pub fn normalize(bytes: &[u8]) -> Result<Vec<u8>, ImageRefused> {
    if bytes.is_empty() {
        return Err(ImageRefused::Empty);
    }
    if bytes.len() > MAX_UPLOAD_BYTES {
        return Err(ImageRefused::TooLarge);
    }
    let format = sniff(bytes).ok_or(ImageRefused::NotAnImage)?;

    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_DIMENSION);
    limits.max_image_height = Some(MAX_SOURCE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|e| match e {
        image::ImageError::Limits(_) => ImageRefused::TooManyPixels,
        _ => ImageRefused::Damaged,
    })?;
    if decoded.width() == 0 || decoded.height() == 0 {
        return Err(ImageRefused::Damaged);
    }

    let fitted = if decoded.width() > STORED_EDGE || decoded.height() > STORED_EDGE {
        // Keeps the aspect ratio: the result fits inside the square.
        decoded.resize(STORED_EDGE, STORED_EDGE, FilterType::Lanczos3)
    } else {
        decoded
    };
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(fitted.to_rgba8())
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        // Encoding pixels we just decoded into memory does not fail on
        // anything the upload controls.
        .map_err(|_| ImageRefused::Damaged)?;
    Ok(png)
}

/// The stored picture, or `None` while the default head shows.
///
/// A row that is not base64 of a PNG was not written by [`store`]; it is
/// logged and treated as no picture rather than served.
pub async fn load(db: &Database) -> Result<Option<Vec<u8>>> {
    let Some(encoded) = db.get_meta(META_KEY).await? else {
        return Ok(None);
    };
    match base64::engine::general_purpose::STANDARD.decode(encoded.as_bytes()) {
        Ok(png) if png.starts_with(PNG_SIGNATURE) => Ok(Some(png)),
        _ => {
            tracing::warn!("stored agent image is not a PNG; showing the default");
            Ok(None)
        }
    }
}

/// Store `png`, the output of [`normalize`].
pub async fn store(db: &Database, png: &[u8]) -> Result<()> {
    anyhow::ensure!(
        png.starts_with(PNG_SIGNATURE),
        "agent image must be normalized before it is stored"
    );
    let encoded = base64::engine::general_purpose::STANDARD.encode(png);
    db.set_meta(META_KEY, &encoded).await
}

/// Go back to the default head.
pub async fn clear(db: &Database) -> Result<()> {
    db.delete_meta(META_KEY).await
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use image::{GenericImageView as _, Rgba, RgbaImage};

    fn encoded(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
        let img = RgbaImage::from_fn(width, height, |x, y| {
            Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255])
        });
        let mut out = Vec::new();
        let dynamic = image::DynamicImage::ImageRgba8(img);
        // JPEG has no alpha channel.
        let dynamic = if format == ImageFormat::Jpeg {
            image::DynamicImage::ImageRgb8(dynamic.to_rgb8())
        } else {
            dynamic
        };
        dynamic
            .write_to(&mut Cursor::new(&mut out), format)
            .expect("encode fixture");
        out
    }

    fn decode_png(png: &[u8]) -> image::DynamicImage {
        image::load_from_memory_with_format(png, ImageFormat::Png).expect("stored PNG decodes")
    }

    #[test]
    fn every_accepted_format_comes_back_as_a_png_of_the_same_picture() {
        for format in [
            ImageFormat::Png,
            ImageFormat::Jpeg,
            ImageFormat::Gif,
            ImageFormat::WebP,
        ] {
            let out = normalize(&encoded(40, 24, format))
                .unwrap_or_else(|e| panic!("{format:?} refused: {e}"));
            assert!(
                out.starts_with(PNG_SIGNATURE),
                "{format:?} not stored as PNG"
            );
            assert_eq!(decode_png(&out).dimensions(), (40, 24), "{format:?}");
        }
    }

    #[test]
    fn a_large_picture_is_scaled_to_fit_keeping_its_shape() {
        let out = normalize(&encoded(2048, 1024, ImageFormat::Png)).expect("accepted");
        assert_eq!(
            decode_png(&out).dimensions(),
            (STORED_EDGE, STORED_EDGE / 2)
        );
    }

    #[test]
    fn executables_named_as_images_are_refused() {
        // The leading bytes of an ELF, a Mach-O (64-bit and fat) and a PE
        // binary, padded as a real file would be. The name is irrelevant:
        // the daemon never sees it.
        let headers: [&[u8]; 4] = [
            b"\x7fELF\x02\x01\x01\x00",
            &[0xCF, 0xFA, 0xED, 0xFE, 0x0C, 0x00, 0x00, 0x01],
            &[0xCA, 0xFE, 0xBA, 0xBE, 0x00, 0x00, 0x00, 0x02],
            b"MZ\x90\x00\x03\x00\x00\x00",
        ];
        for header in headers {
            let mut file = header.to_vec();
            file.resize(4096, 0);
            assert_eq!(
                normalize(&file),
                Err(ImageRefused::NotAnImage),
                "{header:x?}"
            );
        }
    }

    #[test]
    fn svg_is_refused_even_when_it_is_a_valid_picture() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><script>alert(1)</script><rect width="10" height="10"/></svg>"#;
        assert_eq!(normalize(svg), Err(ImageRefused::NotAnImage));
        let with_prolog = [b"<?xml version=\"1.0\"?>".as_slice(), svg].concat();
        assert_eq!(normalize(&with_prolog), Err(ImageRefused::NotAnImage));
    }

    #[test]
    fn formats_outside_the_four_are_refused() {
        // BMP and TIFF decode fine with the image crate; they are still out.
        for format in [ImageFormat::Bmp, ImageFormat::Tiff] {
            assert_eq!(
                normalize(&encoded(8, 8, format)),
                Err(ImageRefused::NotAnImage),
                "{format:?}"
            );
        }
    }

    #[test]
    fn a_truncated_or_garbage_image_is_refused_as_damaged() {
        let png = encoded(64, 64, ImageFormat::Png);
        assert_eq!(normalize(&png[..png.len() / 2]), Err(ImageRefused::Damaged));
        // A real signature followed by noise.
        let mut garbage = PNG_SIGNATURE.to_vec();
        garbage.extend((0..2000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8));
        assert_eq!(normalize(&garbage), Err(ImageRefused::Damaged));
        let jpeg = encoded(64, 64, ImageFormat::Jpeg);
        assert_eq!(normalize(&jpeg[..40]), Err(ImageRefused::Damaged));
    }

    #[test]
    fn an_upload_over_the_cap_is_refused_before_it_is_read() {
        // A valid signature, so only the size can be what refuses it.
        let mut big = PNG_SIGNATURE.to_vec();
        big.resize(MAX_UPLOAD_BYTES + 1, 0);
        assert_eq!(normalize(&big), Err(ImageRefused::TooLarge));
        assert_eq!(normalize(&[]), Err(ImageRefused::Empty));
    }

    #[test]
    fn a_picture_claiming_huge_dimensions_is_refused() {
        // Small on disk, 5000 px wide: a flat colour compresses to almost nothing.
        let wide = RgbaImage::from_pixel(MAX_SOURCE_DIMENSION + 1, 4, Rgba([0, 0, 0, 255]));
        let mut png = Vec::new();
        wide.write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        assert!(png.len() < MAX_UPLOAD_BYTES);
        assert_eq!(normalize(&png), Err(ImageRefused::TooManyPixels));
    }

    #[test]
    fn data_after_the_picture_does_not_survive() {
        // A polyglot: a real PNG with a script appended. The stored file is
        // redrawn from pixels, so the tail is gone.
        let mut polyglot = encoded(16, 16, ImageFormat::Png);
        polyglot.extend_from_slice(b"<script>alert(document.cookie)</script>");
        let out = normalize(&polyglot).expect("the picture itself is fine");
        assert!(!out.windows(8).any(|w| w == b"<script>"));
    }

    #[tokio::test]
    async fn store_load_and_clear_round_trip() {
        let db = Database::test_db().await;
        assert_eq!(load(&db).await.unwrap(), None);

        let png = normalize(&encoded(10, 10, ImageFormat::Png)).unwrap();
        store(&db, &png).await.unwrap();
        assert_eq!(load(&db).await.unwrap(), Some(png));

        clear(&db).await.unwrap();
        assert_eq!(load(&db).await.unwrap(), None);
    }

    #[tokio::test]
    async fn only_a_png_is_ever_stored_or_served() {
        let db = Database::test_db().await;
        assert!(store(&db, b"\x7fELF not a png").await.is_err());
        assert_eq!(load(&db).await.unwrap(), None);

        // A row written some other way is not served.
        let elf = base64::engine::general_purpose::STANDARD.encode(b"\x7fELF");
        db.set_meta(META_KEY, &elf).await.unwrap();
        assert_eq!(load(&db).await.unwrap(), None);
    }
}

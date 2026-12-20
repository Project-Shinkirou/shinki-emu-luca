//! Deterministic PNG frame diff for external golden screenshots.
//!
//! Both inputs are external PNG files read only for comparison. The decoder
//! reuses the existing `image` PNG codec with bounded dimensions and reports
//! counters, a bounding box and a digest of the decoded RGBA8 buffers, so no
//! pixel content or host path is written to the repository.

use std::fs::File;
use std::io::{Cursor, Read};
use std::path::Path;

use serde::Serialize;

use crate::error::LucaError;

/// Maximum accepted width or height of one golden frame.
pub const MAX_FRAME_DIMENSION: u32 = 8192;
/// Maximum accepted pixel count of one golden frame (64 Mi pixels).
pub const MAX_FRAME_PIXELS: u64 = 64 * 1024 * 1024;
/// Maximum accepted PNG file size read from an external path.
pub const MAX_FRAME_PNG_BYTES: u64 = 300 * 1024 * 1024;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const DIGEST_TAG: &[u8] = b"luca-frame-diff-v1\n";

/// One decoded frame as row-major RGBA8 pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Inclusive comparison rectangle in full-image coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl FrameRegion {
    /// Parse a strict `x,y,w,h` decimal specification.
    pub fn parse(spec: &str) -> Result<Self, LucaError> {
        let parts: Vec<&str> = spec.split(',').collect();
        if parts.len() != 4 {
            return Err(LucaError::Invalid(
                "region must be x,y,w,h".to_string(),
            ));
        }
        let mut values = [0u32; 4];
        for (slot, part) in values.iter_mut().zip(parts) {
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(LucaError::Invalid(
                    "region values must be decimal integers".to_string(),
                ));
            }
            *slot = part.parse::<u32>().map_err(|_| {
                LucaError::Invalid("region value is out of range".to_string())
            })?;
        }
        if values[2] == 0 || values[3] == 0 {
            return Err(LucaError::Invalid(
                "region width and height must be positive".to_string(),
            ));
        }
        Ok(Self {
            x: values[0],
            y: values[1],
            width: values[2],
            height: values[3],
        })
    }
}

/// Parse a per-channel tolerance in `0..=255`.
pub fn parse_tolerance(spec: &str) -> Result<u8, LucaError> {
    if spec.is_empty() || !spec.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(LucaError::Invalid(
            "tolerance must be a decimal integer 0..=255".to_string(),
        ));
    }
    spec.parse::<u8>().map_err(|_| {
        LucaError::Invalid("tolerance must be 0..=255".to_string())
    })
}

/// Comparison options; `tolerance` never changes the frame digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameDiffOptions {
    pub tolerance: u8,
    pub region: Option<FrameRegion>,
}

/// Inclusive bounding box of mismatched pixels in full-image coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameBBox {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

/// Deterministic comparison result for one frame pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameDiffReport {
    pub left_width: u32,
    pub left_height: u32,
    pub right_width: u32,
    pub right_height: u32,
    pub tolerance: u8,
    pub region: Option<FrameRegion>,
    pub compared_pixels: u64,
    pub mismatched_pixels: u64,
    pub ratio_ppm: u64,
    pub max_channel_delta: u8,
    pub mean_channel_delta_milli: u64,
    pub bbox: Option<FrameBBox>,
    pub digest: String,
}

#[derive(Serialize)]
struct JsonDims {
    width: u32,
    height: u32,
}

#[derive(Serialize)]
struct JsonRegion {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

#[derive(Serialize)]
struct JsonBBox {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

#[derive(Serialize)]
struct FrameDiffJson<'a> {
    left: JsonDims,
    right: JsonDims,
    tolerance: u8,
    region: Option<JsonRegion>,
    compared_pixels: u64,
    mismatched_pixels: u64,
    ratio_ppm: u64,
    max_channel_delta: u8,
    mean_channel_delta_milli: u64,
    bbox: Option<JsonBBox>,
    digest: &'a str,
}

impl FrameDiffReport {
    pub fn summary_line(&self) -> String {
        let bbox = match self.bbox {
            Some(bbox) => format!("{},{},{},{}", bbox.x0, bbox.y0, bbox.x1, bbox.y1),
            None => "none".to_string(),
        };
        format!(
            "frame_diff_summary left={}x{} right={}x{} mismatched_pixels={} ratio_ppm={} max_channel_delta={} mean_channel_delta_milli={} bbox={} digest={}",
            self.left_width,
            self.left_height,
            self.right_width,
            self.right_height,
            self.mismatched_pixels,
            self.ratio_ppm,
            self.max_channel_delta,
            self.mean_channel_delta_milli,
            bbox,
            self.digest
        )
    }

    pub fn to_json_string(&self) -> String {
        let json = FrameDiffJson {
            left: JsonDims {
                width: self.left_width,
                height: self.left_height,
            },
            right: JsonDims {
                width: self.right_width,
                height: self.right_height,
            },
            tolerance: self.tolerance,
            region: self.region.map(|region| JsonRegion {
                x: region.x,
                y: region.y,
                width: region.width,
                height: region.height,
            }),
            compared_pixels: self.compared_pixels,
            mismatched_pixels: self.mismatched_pixels,
            ratio_ppm: self.ratio_ppm,
            max_channel_delta: self.max_channel_delta,
            mean_channel_delta_milli: self.mean_channel_delta_milli,
            bbox: self.bbox.map(|bbox| JsonBBox {
                x0: bbox.x0,
                y0: bbox.y0,
                x1: bbox.x1,
                y1: bbox.y1,
            }),
            digest: &self.digest,
        };
        serde_json::to_string(&json).unwrap_or_else(|_| "{}".to_string())
    }
}

/// Decode one PNG frame into bounded RGBA8 pixels.
pub fn decode_frame_png(bytes: &[u8]) -> Result<FrameImage, LucaError> {
    if bytes.is_empty() {
        return Err(LucaError::Invalid("frame PNG is empty".to_string()));
    }
    let mut reader =
        image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_FRAME_DIMENSION);
    limits.max_image_height = Some(MAX_FRAME_DIMENSION);
    limits.max_alloc = Some(MAX_FRAME_PIXELS * 4);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|error| LucaError::Invalid(format!("frame PNG decode failed: {error}")))?;
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0
        || height == 0
        || width > MAX_FRAME_DIMENSION
        || height > MAX_FRAME_DIMENSION
    {
        return Err(LucaError::Invalid(format!(
            "frame dimensions {width}x{height} are outside 1..={MAX_FRAME_DIMENSION}"
        )));
    }
    if u64::from(width) * u64::from(height) > MAX_FRAME_PIXELS {
        return Err(LucaError::Invalid(format!(
            "frame dimensions {width}x{height} exceed {MAX_FRAME_PIXELS} pixels"
        )));
    }
    let expected = expected_pixel_bytes(width, height)?;
    let pixels = rgba.into_raw();
    if pixels.len() != expected {
        return Err(LucaError::Invalid(format!(
            "frame buffer is {} bytes, dimensions need {expected}",
            pixels.len()
        )));
    }
    Ok(FrameImage {
        width,
        height,
        pixels,
    })
}

/// Read and decode one external PNG screenshot without modifying it.
pub fn load_frame_png(path: &Path) -> Result<FrameImage, LucaError> {
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_FRAME_PNG_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_FRAME_PNG_BYTES {
        return Err(LucaError::Invalid(format!(
            "frame PNG exceeds {MAX_FRAME_PNG_BYTES} bytes"
        )));
    }
    decode_frame_png(&bytes)
}

/// Decode both PNG inputs and compare them.
pub fn diff_png(
    left: &[u8],
    right: &[u8],
    options: &FrameDiffOptions,
) -> Result<FrameDiffReport, LucaError> {
    let left = decode_frame_png(left)?;
    let right = decode_frame_png(right)?;
    diff_frames(&left, &right, options)
}

/// Compare two decoded frames with the given tolerance and optional region.
pub fn diff_frames(
    left: &FrameImage,
    right: &FrameImage,
    options: &FrameDiffOptions,
) -> Result<FrameDiffReport, LucaError> {
    if left.width != right.width || left.height != right.height {
        return Err(LucaError::Invalid(format!(
            "frame dimensions differ: {}x{} vs {}x{}",
            left.width, left.height, right.width, right.height
        )));
    }
    if left.width == 0 || left.height == 0 {
        return Err(LucaError::Invalid(
            "frame dimensions must be positive".to_string(),
        ));
    }
    let expected = expected_pixel_bytes(left.width, left.height)?;
    if left.pixels.len() != expected || right.pixels.len() != expected {
        return Err(LucaError::Invalid(
            "frame pixel buffer length does not match its dimensions".to_string(),
        ));
    }
    let (rx, ry, rw, rh) = match options.region {
        Some(region) => {
            if region.width == 0 || region.height == 0 {
                return Err(LucaError::Invalid(
                    "region width and height must be positive".to_string(),
                ));
            }
            let end_x = region.x.checked_add(region.width).ok_or_else(|| {
                LucaError::Invalid("region x + width overflows".to_string())
            })?;
            let end_y = region.y.checked_add(region.height).ok_or_else(|| {
                LucaError::Invalid("region y + height overflows".to_string())
            })?;
            if end_x > left.width || end_y > left.height {
                return Err(LucaError::Invalid(format!(
                    "region {}x{}+{}+{} is outside {}x{}",
                    region.width,
                    region.height,
                    region.x,
                    region.y,
                    left.width,
                    left.height
                )));
            }
            (region.x, region.y, region.width, region.height)
        }
        None => (0, 0, left.width, left.height),
    };

    let width_usize = left.width as usize;
    let region_width_usize = rw as usize;
    let mut mismatched_pixels = 0u64;
    let mut max_channel_delta = 0u8;
    let mut total_delta = 0u128;
    let mut bbox: Option<FrameBBox> = None;

    for y in ry..ry + rh {
        let row_start = y as usize * width_usize * 4;
        let start = row_start + rx as usize * 4;
        let row_len = region_width_usize * 4;
        let left_row = &left.pixels[start..start + row_len];
        let right_row = &right.pixels[start..start + row_len];
        let left_pixels = left_row.as_chunks::<4>().0;
        let right_pixels = right_row.as_chunks::<4>().0;
        for (x, (left_pixel, right_pixel)) in (rx..).zip(left_pixels.iter().zip(right_pixels)) {
            let mut pixel_delta = 0u8;
            for channel in 0..4 {
                let delta = left_pixel[channel].abs_diff(right_pixel[channel]);
                total_delta += u128::from(delta);
                if delta > pixel_delta {
                    pixel_delta = delta;
                }
                if delta > max_channel_delta {
                    max_channel_delta = delta;
                }
            }
            if pixel_delta > options.tolerance {
                mismatched_pixels += 1;
                bbox = Some(match bbox {
                    Some(current) => FrameBBox {
                        x0: current.x0.min(x),
                        y0: current.y0.min(y),
                        x1: current.x1.max(x),
                        y1: current.y1.max(y),
                    },
                    None => FrameBBox {
                        x0: x,
                        y0: y,
                        x1: x,
                        y1: y,
                    },
                });
            }
        }
    }

    let compared_pixels = u64::from(rw) * u64::from(rh);
    let compared_u128 = u128::from(compared_pixels);
    let ratio_ppm = (u128::from(mismatched_pixels) * 1_000_000 + compared_u128 / 2)
        .checked_div(compared_u128)
        .and_then(|value| u64::try_from(value).ok())
        .unwrap_or(0);
    let channels = compared_u128 * 4;
    let mean_channel_delta_milli = (total_delta * 1000 + channels / 2)
        .checked_div(channels)
        .and_then(|value| u64::try_from(value).ok())
        .unwrap_or(0);
    let digest = frame_pair_digest(left, right);

    Ok(FrameDiffReport {
        left_width: left.width,
        left_height: left.height,
        right_width: right.width,
        right_height: right.height,
        tolerance: options.tolerance,
        region: options.region,
        compared_pixels,
        mismatched_pixels,
        ratio_ppm,
        max_channel_delta,
        mean_channel_delta_milli,
        bbox,
        digest,
    })
}

fn expected_pixel_bytes(width: u32, height: u32) -> Result<usize, LucaError> {
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| LucaError::Invalid("frame dimensions overflow".to_string()))?;
    let bytes = pixels
        .checked_mul(4)
        .ok_or_else(|| LucaError::Invalid("frame dimensions overflow".to_string()))?;
    usize::try_from(bytes)
        .map_err(|_| LucaError::Invalid("frame dimensions overflow".to_string()))
}

fn frame_pair_digest(left: &FrameImage, right: &FrameImage) -> String {
    let mut hash = FNV_OFFSET;
    hash = fnv1a(DIGEST_TAG, hash);
    for frame in [left, right] {
        hash = fnv1a(&frame.width.to_le_bytes(), hash);
        hash = fnv1a(&frame.height.to_le_bytes(), hash);
        hash = fnv1a(&frame.pixels, hash);
    }
    format!("{hash:016x}")
}

fn fnv1a(bytes: &[u8], mut hash: u64) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "luca-frame-diff-{}-{}-{tag}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |value| value.as_nanos())
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn encode_rgba(width: u32, height: u32, pixels: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive)
            .write_image(pixels, width, height, image::ExtendedColorType::Rgba8)
            .expect("PNG encodes");
        out
    }

    fn solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let pixels = vec![rgba; width as usize * height as usize]
            .into_iter()
            .flatten()
            .collect::<Vec<u8>>();
        encode_rgba(width, height, &pixels)
    }

    #[test]
    fn identical_images_report_zero_difference() {
        let png = solid_png(5, 3, [10, 20, 30, 255]);
        let report = diff_png(&png, &png, &FrameDiffOptions::default()).expect("diff");
        assert_eq!(report.left_width, 5);
        assert_eq!(report.left_height, 3);
        assert_eq!(report.right_width, 5);
        assert_eq!(report.right_height, 3);
        assert_eq!(report.compared_pixels, 15);
        assert_eq!(report.mismatched_pixels, 0);
        assert_eq!(report.ratio_ppm, 0);
        assert_eq!(report.max_channel_delta, 0);
        assert_eq!(report.mean_channel_delta_milli, 0);
        assert_eq!(report.bbox, None);
        assert_eq!(
            report.summary_line(),
            format!(
                "frame_diff_summary left=5x3 right=5x3 mismatched_pixels=0 ratio_ppm=0 max_channel_delta=0 mean_channel_delta_milli=0 bbox=none digest={}",
                report.digest
            )
        );
        assert_eq!(report.digest.len(), 16);
        assert_eq!(report.to_json_string(), report.to_json_string());
    }

    #[test]
    fn single_pixel_difference_reports_bbox_and_ratio() {
        let mut pixels = vec![0u8; 4 * 4 * 4];
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[5, 6, 7, 255]);
        }
        let mut changed = pixels.clone();
        let offset = (4 + 2) * 4;
        changed[offset] = 15;
        let left = encode_rgba(4, 4, &pixels);
        let right = encode_rgba(4, 4, &changed);

        let report = diff_png(&left, &right, &FrameDiffOptions::default()).expect("diff");
        assert_eq!(report.compared_pixels, 16);
        assert_eq!(report.mismatched_pixels, 1);
        assert_eq!(report.ratio_ppm, 62_500);
        assert_eq!(report.max_channel_delta, 10);
        assert_eq!(report.mean_channel_delta_milli, 156);
        assert_eq!(
            report.bbox,
            Some(FrameBBox {
                x0: 2,
                y0: 1,
                x1: 2,
                y1: 1
            })
        );

        let tolerated = diff_png(
            &left,
            &right,
            &FrameDiffOptions {
                tolerance: 10,
                region: None,
            },
        )
        .expect("diff");
        assert_eq!(tolerated.mismatched_pixels, 0);
        assert_eq!(tolerated.ratio_ppm, 0);
        assert_eq!(tolerated.bbox, None);
        assert_eq!(tolerated.max_channel_delta, 10);
        assert_eq!(tolerated.mean_channel_delta_milli, 156);
        assert_eq!(tolerated.digest, report.digest);

        let region = FrameRegion::parse("2,0,2,2").expect("region");
        let limited = diff_png(
            &left,
            &right,
            &FrameDiffOptions {
                tolerance: 0,
                region: Some(region),
            },
        )
        .expect("diff");
        assert_eq!(limited.compared_pixels, 4);
        assert_eq!(limited.mismatched_pixels, 1);
        assert_eq!(limited.ratio_ppm, 250_000);
        assert_eq!(limited.bbox.map(|bbox| (bbox.x0, bbox.y0)), Some((2, 1)));
        assert_eq!(limited.digest, report.digest);

        let outside = diff_png(
            &left,
            &right,
            &FrameDiffOptions {
                tolerance: 0,
                region: Some(FrameRegion::parse("0,0,2,2").expect("region")),
            },
        )
        .expect("diff");
        assert_eq!(outside.mismatched_pixels, 0);
        assert_eq!(outside.bbox, None);
    }

    #[test]
    fn dimension_mismatch_and_invalid_regions_are_rejected() {
        let left = decode_frame_png(&solid_png(4, 4, [1, 2, 3, 255])).expect("left");
        let right = decode_frame_png(&solid_png(4, 3, [1, 2, 3, 255])).expect("right");
        let error = diff_frames(&left, &right, &FrameDiffOptions::default())
            .expect_err("dimensions differ");
        assert!(matches!(error, LucaError::Invalid(_)));

        let out_of_bounds = diff_frames(
            &left,
            &left,
            &FrameDiffOptions {
                tolerance: 0,
                region: Some(FrameRegion {
                    x: 1,
                    y: 1,
                    width: 4,
                    height: 1,
                }),
            },
        )
        .expect_err("region out of bounds");
        assert!(matches!(out_of_bounds, LucaError::Invalid(_)));

        let overflow = diff_frames(
            &left,
            &left,
            &FrameDiffOptions {
                tolerance: 0,
                region: Some(FrameRegion {
                    x: u32::MAX,
                    y: 0,
                    width: 2,
                    height: 1,
                }),
            },
        )
        .expect_err("region overflows");
        assert!(matches!(overflow, LucaError::Invalid(_)));

        let empty = diff_frames(
            &left,
            &left,
            &FrameDiffOptions {
                tolerance: 0,
                region: Some(FrameRegion {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 1,
                }),
            },
        )
        .expect_err("region is empty");
        assert!(matches!(empty, LucaError::Invalid(_)));
    }

    #[test]
    fn rejects_corrupt_and_oversized_png() {
        let good = solid_png(2, 2, [9, 8, 7, 255]);
        assert!(decode_frame_png(&[]).is_err());
        assert!(decode_frame_png(b"not a png").is_err());
        assert!(decode_frame_png(&good[..good.len() / 2]).is_err());
        assert!(decode_frame_png(&solid_png(8193, 1, [0, 0, 0, 255])).is_err());
        assert!(decode_frame_png(&solid_png(1, 8193, [0, 0, 0, 255])).is_err());
        assert!(diff_png(&good, &good, &FrameDiffOptions::default()).is_ok());

        let boundary = decode_frame_png(&solid_png(8192, 1, [0, 0, 0, 255]))
            .expect("dimension limit is inclusive");
        assert_eq!(boundary.width, 8192);
        assert_eq!(boundary.height, 1);
    }

    #[test]
    fn frame_diff_rejects_corrupt_or_oversized_images_and_is_deterministic() {
        let dir = TempDir::new("anti-fault");
        let left_path = dir.0.join("left.png");
        let right_path = dir.0.join("right.png");
        let left_bytes = solid_png(6, 4, [40, 50, 60, 255]);
        let mut right_pixels = vec![0u8; 6 * 4 * 4];
        for pixel in right_pixels.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&[40, 50, 60, 255]);
        }
        right_pixels[(2 * 6 + 3) * 4] = 90;
        let right_bytes = encode_rgba(6, 4, &right_pixels);
        fs::write(&left_path, &left_bytes).expect("left written");
        fs::write(&right_path, &right_bytes).expect("right written");

        let corrupt_path = dir.0.join("corrupt.png");
        fs::write(&corrupt_path, b"\x89PNG\r\n\x1a\nbroken").expect("corrupt written");
        assert!(load_frame_png(&corrupt_path).is_err());
        assert!(load_frame_png(&dir.0).is_err());

        let oversized_path = dir.0.join("oversized.png");
        fs::write(
            &oversized_path,
            solid_png(8193, 1, [0, 0, 0, 255]),
        )
        .expect("oversized written");
        assert!(load_frame_png(&oversized_path).is_err());

        let left_before = fs::read(&left_path).expect("left read");
        let right_before = fs::read(&right_path).expect("right read");
        let left = load_frame_png(&left_path).expect("left decodes");
        let right = load_frame_png(&right_path).expect("right decodes");
        let options = FrameDiffOptions {
            tolerance: 0,
            region: None,
        };
        let first = diff_frames(&left, &right, &options).expect("first diff");
        let second = diff_frames(&left, &right, &options).expect("second diff");
        assert_eq!(first.summary_line(), second.summary_line());
        assert_eq!(first.to_json_string(), second.to_json_string());
        assert_eq!(first.digest, second.digest);
        assert_eq!(first.mismatched_pixels, 1);
        assert_eq!(first.bbox.map(|bbox| (bbox.x0, bbox.y0)), Some((3, 2)));
        assert_eq!(fs::read(&left_path).expect("left reread"), left_before);
        assert_eq!(fs::read(&right_path).expect("right reread"), right_before);

        assert_eq!(parse_tolerance("0").expect("zero tolerance"), 0);
        assert_eq!(parse_tolerance("255").expect("max tolerance"), 255);
        assert!(parse_tolerance("256").is_err());
        assert!(parse_tolerance("-1").is_err());
        assert!(parse_tolerance("abc").is_err());
        assert!(FrameRegion::parse("0,0,0,1").is_err());
        assert!(FrameRegion::parse("1,2,3").is_err());
        assert!(FrameRegion::parse("1,2,3,x").is_err());
    }
}

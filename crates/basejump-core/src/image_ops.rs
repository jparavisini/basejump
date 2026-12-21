use std::io::Cursor;
use std::sync::OnceLock;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::{Rgb, RgbImage};
use thiserror::Error;

use crate::platform::{CoordinateTransform, PixelFormat, RawFrame, Rect};

#[derive(Debug, Error)]
pub enum ImageError {
    #[error("invalid raw frame dimensions: {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },
    #[error("raw frame buffer size mismatch: expected {expected} bytes, got {actual}")]
    BufferSize { expected: usize, actual: usize },
    #[error("failed to encode JPEG: {0}")]
    Encode(String),
}

/// Processed, privacy-redacted, downscaled frame ready for VLM consumption and diffing.
/// JPEG + Base64 encoding is deferred via `OnceLock` so settle/diff frames never pay encode cost.
#[derive(Debug, Clone)]
pub struct ProcessedFrame {
    pub rgb: RgbImage,
    pub transform: CoordinateTransform,
    jpeg_quality: u8,
    jpeg_data_url: OnceLock<String>,
}

impl ProcessedFrame {
    pub fn width(&self) -> u32 {
        self.rgb.width()
    }

    pub fn height(&self) -> u32 {
        self.rgb.height()
    }

    /// Lazily encodes the frame to a `data:image/jpeg;base64,...` URL on first call and caches it.
    pub fn jpeg_data_url(&self) -> Result<&str, ImageError> {
        if let Some(cached) = self.jpeg_data_url.get() {
            return Ok(cached.as_str());
        }
        let encoded = encode_jpeg_data_url(&self.rgb, self.jpeg_quality)?;
        let stored = self.jpeg_data_url.get_or_init(|| encoded);
        Ok(stored.as_str())
    }

    #[cfg(test)]
    pub(crate) fn is_jpeg_encoded(&self) -> bool {
        self.jpeg_data_url.get().is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiffMetrics {
    /// Percentage [0.0, 100.0] of pixels in the local region around the target that changed.
    pub local_diff_pct: Option<f64>,
    /// Percentage [0.0, 100.0] of pixels across the full frame that changed.
    pub global_diff_pct: f64,
}

/// Single-pass BGRA/RGBA -> downscaled RGB conversion with privacy redaction in downscaled space
/// (+1px outward expansion so secret pixels never bleed across filter boundaries) and lazy JPEG.
pub fn process_frame(
    raw: &RawFrame,
    max_width: u32,
    jpeg_quality: u8,
) -> Result<ProcessedFrame, ImageError> {
    let src_w = raw.transform.raw_width;
    let src_h = raw.transform.raw_height;
    if src_w == 0 || src_h == 0 {
        return Err(ImageError::InvalidDimensions {
            width: src_w,
            height: src_h,
        });
    }
    let expected = (src_w as usize)
        .checked_mul(src_h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or(ImageError::InvalidDimensions {
            width: src_w,
            height: src_h,
        })?;
    if raw.pixels.len() != expected {
        return Err(ImageError::BufferSize {
            expected,
            actual: raw.pixels.len(),
        });
    }

    let (dst_w, dst_h) = if max_width > 0 && src_w > max_width {
        let new_h = ((src_h as f64) * (max_width as f64) / (src_w as f64))
            .round()
            .max(1.0) as u32;
        (max_width, new_h)
    } else {
        (src_w, src_h)
    };

    let dst_buf = if dst_w == src_w && dst_h == src_h {
        convert_1x(&raw.pixels, raw.format, src_w, src_h)
    } else if dst_w.checked_mul(2) == Some(src_w) && dst_h.checked_mul(2) == Some(src_h) {
        downscale_2x(&raw.pixels, raw.format, src_w, dst_w, dst_h)
    } else if dst_w.checked_mul(4) == Some(src_w) && dst_h.checked_mul(4) == Some(src_h) {
        downscale_4x(&raw.pixels, raw.format, src_w, dst_w, dst_h)
    } else {
        downscale_bilinear(&raw.pixels, raw.format, src_w, src_h, dst_w, dst_h)
    };

    let mut rgb = RgbImage::from_raw(dst_w, dst_h, dst_buf).ok_or(ImageError::BufferSize {
        expected,
        actual: raw.pixels.len(),
    })?;

    // Redact directly in downscaled space, expanded by +1px outward on all four sides so no
    // filter tap overlapping a redacted source region can ever bleed secret edge pixels.
    apply_redactions_expanded(&mut rgb, &raw.redact_rects);

    Ok(ProcessedFrame {
        rgb,
        transform: raw.transform,
        jpeg_quality,
        jpeg_data_url: OnceLock::new(),
    })
}

fn encode_jpeg_data_url(rgb: &RgbImage, jpeg_quality: u8) -> Result<String, ImageError> {
    let mut jpeg_bytes = Vec::with_capacity((rgb.width() as usize * rgb.height() as usize) / 8);
    let mut encoder = JpegEncoder::new_with_quality(Cursor::new(&mut jpeg_bytes), jpeg_quality);
    encoder
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| ImageError::Encode(e.to_string()))?;

    const PREFIX: &str = "data:image/jpeg;base64,";
    let b64_len = (jpeg_bytes.len().div_ceil(3)) * 4;
    let mut out = String::with_capacity(PREFIX.len() + b64_len);
    out.push_str(PREFIX);
    STANDARD.encode_string(&jpeg_bytes, &mut out);
    Ok(out)
}

#[inline]
fn channel_order(format: PixelFormat) -> (usize, usize, usize) {
    match format {
        PixelFormat::Rgba8 => (0, 1, 2),
        PixelFormat::Bgra8 => (2, 1, 0),
    }
}

fn convert_1x(pixels: &[u8], format: PixelFormat, w: u32, h: u32) -> Vec<u8> {
    let (r_i, g_i, b_i) = channel_order(format);
    let mut out = Vec::with_capacity((w as usize) * (h as usize) * 3);
    for px in pixels.as_chunks::<4>().0 {
        out.push(px[r_i]);
        out.push(px[g_i]);
        out.push(px[b_i]);
    }
    out
}

/// Exact 2x2 area-box downscale directly from BGRA/RGBA into target RGB buffer.
/// Matches 2560x1664 Retina -> 1280x832 with zero intermediate full-res RGB allocation.
fn downscale_2x(pixels: &[u8], format: PixelFormat, src_w: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let (r_i, g_i, b_i) = channel_order(format);
    let src_stride = (src_w as usize) * 4;
    let dst_w_usize = dst_w as usize;
    let dst_h_usize = dst_h as usize;
    let mut out = Vec::with_capacity(dst_w_usize * dst_h_usize * 3);

    for dy in 0..dst_h_usize {
        let row0_off = (dy * 2) * src_stride;
        let row1_off = row0_off + src_stride;
        let row0 = &pixels[row0_off..row0_off + src_stride];
        let row1 = &pixels[row1_off..row1_off + src_stride];

        for dx in 0..dst_w_usize {
            let x0 = dx * 8;
            let x1 = x0 + 4;
            let r = (row0[x0 + r_i] as u32
                + row0[x1 + r_i] as u32
                + row1[x0 + r_i] as u32
                + row1[x1 + r_i] as u32
                + 2)
                >> 2;
            let g = (row0[x0 + g_i] as u32
                + row0[x1 + g_i] as u32
                + row1[x0 + g_i] as u32
                + row1[x1 + g_i] as u32
                + 2)
                >> 2;
            let b = (row0[x0 + b_i] as u32
                + row0[x1 + b_i] as u32
                + row1[x0 + b_i] as u32
                + row1[x1 + b_i] as u32
                + 2)
                >> 2;
            out.push(r as u8);
            out.push(g as u8);
            out.push(b as u8);
        }
    }
    out
}

/// Exact 4x4 area-box downscale directly from BGRA/RGBA into target RGB buffer (e.g. 5K -> 1280).
fn downscale_4x(pixels: &[u8], format: PixelFormat, src_w: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let (r_i, g_i, b_i) = channel_order(format);
    let src_stride = (src_w as usize) * 4;
    let dst_w_usize = dst_w as usize;
    let dst_h_usize = dst_h as usize;
    let mut out = Vec::with_capacity(dst_w_usize * dst_h_usize * 3);

    for dy in 0..dst_h_usize {
        let base_y = dy * 4;
        for dx in 0..dst_w_usize {
            let base_x = dx * 16;
            let (mut sr, mut sg, mut sb) = (0u32, 0u32, 0u32);
            for ky in 0..4 {
                let row_off = (base_y + ky) * src_stride + base_x;
                for kx in 0..4 {
                    let off = row_off + kx * 4;
                    sr += pixels[off + r_i] as u32;
                    sg += pixels[off + g_i] as u32;
                    sb += pixels[off + b_i] as u32;
                }
            }
            out.push(((sr + 8) >> 4) as u8);
            out.push(((sg + 8) >> 4) as u8);
            out.push(((sb + 8) >> 4) as u8);
        }
    }
    out
}

/// Clean single-pass bilinear fallback directly from raw BGRA/RGBA into target RGB buffer.
fn downscale_bilinear(
    pixels: &[u8],
    format: PixelFormat,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let (r_i, g_i, b_i) = channel_order(format);
    let src_stride = (src_w as usize) * 4;
    let max_sx = src_w.saturating_sub(1) as usize;
    let max_sy = src_h.saturating_sub(1) as usize;
    let scale_x = (src_w as f64) / (dst_w.max(1) as f64);
    let scale_y = (src_h as f64) / (dst_h.max(1) as f64);

    // Precompute X tap indices and fixed-point weights (0..=256) once per frame.
    let mut x_taps: Vec<(usize, usize, u32, u32)> = Vec::with_capacity(dst_w as usize);
    for dx in 0..dst_w {
        let fx = ((dx as f64 + 0.5) * scale_x - 0.5).clamp(0.0, max_sx as f64);
        let x0 = fx.floor() as usize;
        let x1 = (x0 + 1).min(max_sx);
        let wx1 = ((fx - x0 as f64) * 256.0).round() as u32;
        let wx0 = 256 - wx1;
        x_taps.push((x0 * 4, x1 * 4, wx0, wx1));
    }

    let mut out = Vec::with_capacity((dst_w as usize) * (dst_h as usize) * 3);
    for dy in 0..dst_h {
        let fy = ((dy as f64 + 0.5) * scale_y - 0.5).clamp(0.0, max_sy as f64);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(max_sy);
        let wy1 = ((fy - y0 as f64) * 256.0).round() as u32;
        let wy0 = 256 - wy1;
        let row0 = &pixels[y0 * src_stride..(y0 + 1) * src_stride];
        let row1 = &pixels[y1 * src_stride..(y1 + 1) * src_stride];

        for &(x0, x1, wx0, wx1) in &x_taps {
            let w00 = wx0 * wy0;
            let w10 = wx1 * wy0;
            let w01 = wx0 * wy1;
            let w11 = wx1 * wy1;

            let r = (row0[x0 + r_i] as u32 * w00
                + row0[x1 + r_i] as u32 * w10
                + row1[x0 + r_i] as u32 * w01
                + row1[x1 + r_i] as u32 * w11
                + 32_768)
                >> 16;
            let g = (row0[x0 + g_i] as u32 * w00
                + row0[x1 + g_i] as u32 * w10
                + row1[x0 + g_i] as u32 * w01
                + row1[x1 + g_i] as u32 * w11
                + 32_768)
                >> 16;
            let b = (row0[x0 + b_i] as u32 * w00
                + row0[x1 + b_i] as u32 * w10
                + row1[x0 + b_i] as u32 * w01
                + row1[x1 + b_i] as u32 * w11
                + 32_768)
                >> 16;

            out.push(r as u8);
            out.push(g as u8);
            out.push(b as u8);
        }
    }
    out
}

fn apply_redactions_expanded(img: &mut RgbImage, rects: &[Rect]) {
    let w = img.width();
    let h = img.height();
    for rect in rects {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            continue;
        }
        let x0 = ((rect.x.clamp(0.0, 1.0)) * (w as f64)).floor().max(0.0) as u32;
        let y0 = ((rect.y.clamp(0.0, 1.0)) * (h as f64)).floor().max(0.0) as u32;
        let x1 = (((rect.x + rect.width).clamp(0.0, 1.0)) * (w as f64))
            .ceil()
            .max(0.0) as u32;
        let y1 = (((rect.y + rect.height).clamp(0.0, 1.0)) * (h as f64))
            .ceil()
            .max(0.0) as u32;

        // Expand +1px outward on every edge to cover any downscale filter tap that touched the rect.
        let rx0 = x0.saturating_sub(1);
        let ry0 = y0.saturating_sub(1);
        let rx1 = x1.saturating_add(1).min(w);
        let ry1 = y1.saturating_add(1).min(h);

        for y in ry0..ry1 {
            for x in rx0..rx1 {
                img.put_pixel(x, y, Rgb([0, 0, 0]));
            }
        }
    }
}

/// Computes global and optional local (96x96 patch around normalized target) diff percentages.
/// Uses a per-pixel channel delta noise floor (`channel_threshold = 12`) to ignore subpixel antialiasing/JPEG jitter.
pub fn compute_diff(
    before: &RgbImage,
    after: &RgbImage,
    target_norm: Option<(f64, f64)>,
) -> DiffMetrics {
    if before.dimensions() != after.dimensions() {
        return DiffMetrics {
            local_diff_pct: target_norm.map(|_| 100.0),
            global_diff_pct: 100.0,
        };
    }

    const CHANNEL_NOISE_FLOOR: i16 = 12;
    let w = before.width();
    let h = before.height();
    let total_pixels = (w as usize) * (h as usize);
    if total_pixels == 0 {
        return DiffMetrics {
            local_diff_pct: target_norm.map(|_| 0.0),
            global_diff_pct: 0.0,
        };
    }

    let b_raw = before.as_raw();
    let a_raw = after.as_raw();
    let mut changed_global = 0usize;
    for (bp, ap) in b_raw
        .as_chunks::<3>()
        .0
        .iter()
        .zip(a_raw.as_chunks::<3>().0.iter())
    {
        if pixel_changed(bp, ap, CHANNEL_NOISE_FLOOR) {
            changed_global += 1;
        }
    }
    let global_diff_pct = (changed_global as f64) * 100.0 / (total_pixels as f64);

    let local_diff_pct = target_norm.map(|(nx, ny)| {
        let cx = ((nx.clamp(0.0, 1.0)) * (w as f64)).round() as i64;
        let cy = ((ny.clamp(0.0, 1.0)) * (h as f64)).round() as i64;
        let half = 48i64;
        let x0 = (cx - half).max(0) as u32;
        let y0 = (cy - half).max(0) as u32;
        let x1 = (cx + half).min(w as i64) as u32;
        let y1 = (cy + half).min(h as i64) as u32;

        let mut local_total = 0usize;
        let mut local_changed = 0usize;
        for y in y0..y1 {
            for x in x0..x1 {
                let bp = before.get_pixel(x, y).0;
                let ap = after.get_pixel(x, y).0;
                local_total += 1;
                if pixel_changed(&bp, &ap, CHANNEL_NOISE_FLOOR) {
                    local_changed += 1;
                }
            }
        }
        if local_total == 0 {
            0.0
        } else {
            (local_changed as f64) * 100.0 / (local_total as f64)
        }
    });

    DiffMetrics {
        local_diff_pct,
        global_diff_pct,
    }
}

#[inline]
fn pixel_changed(a: &[u8], b: &[u8], threshold: i16) -> bool {
    (a[0] as i16 - b[0] as i16).abs() > threshold
        || (a[1] as i16 - b[1] as i16).abs() > threshold
        || (a[2] as i16 - b[2] as i16).abs() > threshold
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::FakePlatform;

    #[test]
    fn redacts_password_region_before_downscale() {
        let mut raw = FakePlatform::solid_frame(200, 100, [255, 255, 255, 255], "Login");
        raw.redact_rects.push(Rect {
            x: 0.25,
            y: 0.25,
            width: 0.5,
            height: 0.5,
        });
        let processed = process_frame(&raw, 100, 80).expect("process");
        assert_eq!(processed.width(), 100);
        assert_eq!(processed.height(), 50);
        // Lazy JPEG must NOT have encoded yet!
        assert!(!processed.is_jpeg_encoded());
        // Center pixel must be blacked out
        let center = processed.rgb.get_pixel(50, 25).0;
        assert_eq!(center, [0, 0, 0]);
        // Corner pixel remains white
        let corner = processed.rgb.get_pixel(2, 2).0;
        assert_eq!(corner, [255, 255, 255]);

        let url = processed.jpeg_data_url().expect("lazy encode");
        assert!(processed.is_jpeg_encoded());
        assert!(url.starts_with("data:image/jpeg;base64,"));
        // Second call hits OnceLock cache
        assert_eq!(processed.jpeg_data_url().unwrap(), url);
    }

    #[test]
    fn fast_2x_retina_downscale_lazy_jpeg_and_zero_secret_bleed() {
        // 2560x1664 BGRA8 Retina frame -> exact 2x downscale to 1280x832.
        let w = 2560u32;
        let h = 1664u32;
        let mut pixels = vec![0u8; (w as usize) * (h as usize) * 4];
        // Fill background with pure blue in BGRA ([255, 0, 0, 255])
        for px in pixels.as_chunks_mut::<4>().0 {
            px[0] = 255; // B
            px[1] = 0; // G
            px[2] = 0; // R
            px[3] = 255; // A
        }
        // Paint a bright-red "secret password" inside normalized [0.40..0.60, 0.40..0.60]
        let sx0 = (0.40 * w as f64) as u32;
        let sx1 = (0.60 * w as f64) as u32;
        let sy0 = (0.40 * h as f64) as u32;
        let sy1 = (0.60 * h as f64) as u32;
        for y in sy0..sy1 {
            let row = (y as usize) * (w as usize) * 4;
            for x in sx0..sx1 {
                let off = row + (x as usize) * 4;
                pixels[off] = 0; // B
                pixels[off + 1] = 0; // G
                pixels[off + 2] = 255; // R (secret!)
                pixels[off + 3] = 255;
            }
        }

        let raw = RawFrame {
            pixels,
            format: PixelFormat::Bgra8,
            transform: CoordinateTransform {
                display_origin_x: 0.0,
                display_origin_y: 0.0,
                logical_width: 1280.0,
                logical_height: 832.0,
                raw_width: w,
                raw_height: h,
            },
            redact_rects: vec![Rect {
                x: 0.40,
                y: 0.40,
                width: 0.20,
                height: 0.20,
            }],
            focus: None,
        };

        let processed = process_frame(&raw, 1280, 80).expect("2x Retina process");
        assert_eq!(processed.width(), 1280);
        assert_eq!(processed.height(), 832);
        // Settle diff frame never pays JPEG+Base64 encoding cost
        assert!(!processed.is_jpeg_encoded());

        // Zero red channel bleed anywhere in the entire downscaled frame!
        let max_red = processed.rgb.pixels().map(|p| p.0[0]).max().unwrap_or(0);
        assert_eq!(
            max_red, 0,
            "secret red pixel bled outside expanded redaction mask"
        );
        // Background decoded correctly from BGRA -> RGB blue
        assert_eq!(processed.rgb.get_pixel(10, 10).0, [0, 0, 255]);
        // Center of redacted region is black
        assert_eq!(processed.rgb.get_pixel(640, 416).0, [0, 0, 0]);

        // Now trigger lazy JPEG+Base64 encode
        let url = processed.jpeg_data_url().expect("jpeg encode");
        assert!(url.starts_with("data:image/jpeg;base64,"));
        assert!(processed.is_jpeg_encoded());
    }

    #[test]
    fn bilinear_fallback_and_4x_downscale_preserve_colors() {
        // 4x: 400x200 -> 100x50
        let raw4 = FakePlatform::solid_frame(400, 200, [10, 120, 230, 255], "4x");
        let p4 = process_frame(&raw4, 100, 80).unwrap();
        assert_eq!((p4.width(), p4.height()), (100, 50));
        assert_eq!(p4.rgb.get_pixel(50, 25).0, [10, 120, 230]);

        // Bilinear fallback: 300x150 -> 100x50 (3x ratio)
        let raw3 = FakePlatform::solid_frame(300, 150, [20, 140, 210, 255], "3x");
        let p3 = process_frame(&raw3, 100, 80).unwrap();
        assert_eq!((p3.width(), p3.height()), (100, 50));
        assert_eq!(p3.rgb.get_pixel(50, 25).0, [20, 140, 210]);
    }

    #[test]
    fn computes_local_and_global_diff() {
        let before = FakePlatform::solid_frame(100, 100, [10, 10, 10, 255], "A");
        let p_before = process_frame(&before, 100, 80).unwrap();

        let mut after_img = p_before.rgb.clone();
        // Mutate a 10x10 square near (50, 50)
        for y in 45..55 {
            for x in 45..55 {
                after_img.put_pixel(x, y, Rgb([240, 240, 240]));
            }
        }
        let metrics = compute_diff(&p_before.rgb, &after_img, Some((0.5, 0.5)));
        assert!((metrics.global_diff_pct - 1.0).abs() < 0.05);
        assert!(metrics.local_diff_pct.unwrap() > 1.0);

        let unchanged = compute_diff(&p_before.rgb, &p_before.rgb, Some((0.5, 0.5)));
        assert_eq!(unchanged.global_diff_pct, 0.0);
        assert_eq!(unchanged.local_diff_pct, Some(0.0));
    }

    #[test]
    fn rejects_zero_and_overflowing_dimensions_without_panicking() {
        let mk_raw = |w: u32, h: u32| RawFrame {
            pixels: Vec::new(),
            format: PixelFormat::Bgra8,
            transform: CoordinateTransform {
                display_origin_x: 0.0,
                display_origin_y: 0.0,
                logical_width: 1280.0,
                logical_height: 800.0,
                raw_width: w,
                raw_height: h,
            },
            redact_rects: Vec::new(),
            focus: None,
        };

        // Previously panicked in downscale_bilinear when src_w > max_width && src_h == 0.
        assert!(matches!(
            process_frame(&mk_raw(2560, 0), 1280, 80),
            Err(ImageError::InvalidDimensions {
                width: 2560,
                height: 0
            })
        ));
        assert!(matches!(
            process_frame(&mk_raw(0, 100), 1280, 80),
            Err(ImageError::InvalidDimensions {
                width: 0,
                height: 100
            })
        ));
        assert!(matches!(
            process_frame(&mk_raw(u32::MAX, u32::MAX), 1280, 80),
            Err(ImageError::InvalidDimensions { .. })
        ));
    }
}

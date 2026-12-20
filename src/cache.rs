//! Compact, zero-SQLite `WRG8` cover thumbnail cache backed directly by
//! `kindle_hw::DiskCache` (content-addressed SHA-256 `.gray8` files, atomic
//! rename writes, and bounded LRU eviction).

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use kindle_hw::disk_cache::{DiskCache, DiskCacheConfig, MaintenanceRequest};
use kindle_imaging::{
    ImageAdmissionLimits, SourceRect, decode_jpeg_direct_luma, decode_png_any_luma_with_cancel,
    decode_webp_direct_luma, resize_gray_triangle_q15,
};
use sha2::{Digest, Sha256};

pub const GRAY8_RAW_MAGIC: &[u8; 4] = b"WRG8";
pub const GRAY8_RAW_HEADER_LEN: usize = 12;
const MAX_COVER_INPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_COVER_DECODE_DIM: u32 = 4096;
const MAX_COVER_DECODE_ALLOC: u64 = 24 * 1024 * 1024;

/// Owned 8-bit grayscale frame produced without pulling in the `image` crate.
pub(crate) struct GrayFrame {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl GrayFrame {
    pub(crate) fn from_raw(width: u32, height: u32, pixels: Vec<u8>) -> Option<Self> {
        let expected = (width as usize).checked_mul(height as usize)?;
        (pixels.len() == expected).then_some(Self {
            width,
            height,
            pixels,
        })
    }

    pub(crate) const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    #[cfg(test)]
    pub(crate) fn as_raw(&self) -> &Vec<u8> {
        &self.pixels
    }

    pub(crate) fn into_raw(self) -> Vec<u8> {
        self.pixels
    }
}

/// A checked raw 8bpp grayscale thumbnail (`WRG8` header + row-major L8 pixels),
/// prepared without cache access for zero-decompression shelf loading.
pub struct PreparedGray8 {
    encoded: Vec<u8>,
    grayscale: GrayFrame,
}

impl std::fmt::Debug for PreparedGray8 {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreparedGray8")
            .field("dimensions", &self.grayscale.dimensions())
            .field("encoded_bytes", &self.encoded.len())
            .finish()
    }
}

impl PreparedGray8 {
    pub(crate) fn into_gray(self) -> GrayFrame {
        self.grayscale
    }
}

/// Decode and validate a raw 8bpp grayscale payload (`WRG8` + LE u32 width/height + L8 pixels).
pub fn decode_gray8_raw(bytes: &[u8], bounds: (u32, u32)) -> Option<(u32, u32, &[u8])> {
    if bytes.len() < GRAY8_RAW_HEADER_LEN || &bytes[..4] != GRAY8_RAW_MAGIC {
        return None;
    }
    let width = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let height = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    if width == 0 || height == 0 || width > bounds.0 || height > bounds.1 {
        return None;
    }
    let pixel_count = (width as usize).checked_mul(height as usize)?;
    if bytes.len() != GRAY8_RAW_HEADER_LEN.checked_add(pixel_count)? {
        return None;
    }
    Some((width, height, &bytes[GRAY8_RAW_HEADER_LEN..]))
}

fn encode_wrg8(width: u32, height: u32, pixels: &[u8]) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(GRAY8_RAW_HEADER_LEN + pixels.len());
    encoded.extend_from_slice(GRAY8_RAW_MAGIC);
    encoded.extend_from_slice(&width.to_le_bytes());
    encoded.extend_from_slice(&height.to_le_bytes());
    encoded.extend_from_slice(pixels);
    encoded
}

fn cover_center_crop(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> SourceRect {
    let sw = u64::from(src_w.max(1));
    let sh = u64::from(src_h.max(1));
    let dw = u64::from(dst_w.max(1));
    let dh = u64::from(dst_h.max(1));
    if sw * dh > sh * dw {
        let crop_w = ((sh * dw + dh / 2) / dh).clamp(1, sw) as u32;
        let x = (src_w.saturating_sub(crop_w)) / 2;
        SourceRect {
            x,
            y: 0,
            width: crop_w,
            height: src_h.max(1),
        }
    } else if sw * dh < sh * dw {
        let crop_h = ((sw * dh + dw / 2) / dw).clamp(1, sh) as u32;
        let y = (src_h.saturating_sub(crop_h)) / 2;
        SourceRect {
            x: 0,
            y,
            width: src_w.max(1),
            height: crop_h,
        }
    } else {
        SourceRect::full(src_w.max(1), src_h.max(1))
    }
}

fn fit_dimensions(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w <= max_w && src_h <= max_h {
        return (src_w, src_h);
    }
    let sw = u64::from(src_w);
    let sh = u64::from(src_h);
    let mw = u64::from(max_w);
    let mh = u64::from(max_h);
    if sw * mh >= sh * mw {
        let h = ((sh * mw + sw / 2) / sw).clamp(1, mh) as u32;
        (max_w, h)
    } else {
        let w = ((sw * mh + sh / 2) / sh).clamp(1, mw) as u32;
        (w, max_h)
    }
}

fn decode_to_gray8_bounded(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_COVER_INPUT_BYTES,
        "cover image size out of bounds"
    );

    if let Some((w, h, pixels)) =
        decode_gray8_raw(bytes, (MAX_COVER_DECODE_DIM, MAX_COVER_DECODE_DIM))
    {
        return Ok((w, h, pixels.to_vec()));
    }

    const MAX_DIM_USIZE: usize = MAX_COVER_DECODE_DIM as usize;
    const MAX_PIXELS: usize = MAX_COVER_DECODE_ALLOC as usize;

    // Fast path 1: direct-luma JPEG (skips RGB/YCbCr expansion).
    if bytes.len() >= 3
        && bytes[0] == 0xFF
        && bytes[1] == 0xD8
        && let Ok(Some((w, h, pixels))) =
            decode_jpeg_direct_luma(bytes, MAX_DIM_USIZE, MAX_DIM_USIZE, MAX_PIXELS)
        && w > 0
        && h > 0
    {
        return Ok((w, h, pixels));
    }

    // Fast path 2: direct-luma WebP.
    if bytes.len() >= 12
        && &bytes[0..4] == b"RIFF"
        && &bytes[8..12] == b"WEBP"
        && let Ok(Some((w, h, pixels))) =
            decode_webp_direct_luma(bytes, MAX_DIM_USIZE, MAX_DIM_USIZE, MAX_PIXELS)
        && w > 0
        && h > 0
    {
        return Ok((w, h, pixels));
    }

    // Fast path 3: direct/expanded PNG-to-Gray8 via `kindle-imaging` (`png-luma`).
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let limits = ImageAdmissionLimits {
            max_encoded_bytes: MAX_COVER_INPUT_BYTES,
            max_width: MAX_COVER_DECODE_DIM,
            max_height: MAX_COVER_DECODE_DIM,
            max_pixels: MAX_COVER_DECODE_ALLOC,
            max_decoded_bytes: MAX_COVER_DECODE_ALLOC as usize,
        };
        let (w, h, pixels) = decode_png_any_luma_with_cancel(bytes, limits, None, || false)
            .context("decode PNG cover image")?;
        ensure!(w > 0 && h > 0, "cover image has zero dimensions");
        return Ok((w, h, pixels));
    }

    bail!("unsupported cover image format")
}

fn cache_filename(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    let mut out = String::with_capacity(64 + 6);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out.push_str(".gray8");
    out
}

pub struct FileCache {
    disk: DiskCache,
}

impl FileCache {
    /// Open a bounded `WRG8` disk cache rooted at `root` without running
    /// blocking directory maintenance on the critical path.
    pub fn open_deferred_maintenance(root: impl AsRef<Path>, maximum_bytes: u64) -> Result<Self> {
        ensure!(maximum_bytes > 0, "invalid cache budget");
        let root = root.as_ref();
        fs::create_dir_all(root).context("create file cache directory")?;
        let config = DiskCacheConfig {
            extension: ".gray8".to_owned(),
            temp_prefix: ".wrg8-".to_owned(),
            budget_bytes: maximum_bytes,
            file_limit: 2048,
            max_object_bytes: MAX_COVER_INPUT_BYTES as u64,
        };
        Ok(Self {
            disk: DiskCache::new(root, config),
        })
    }

    /// Decode, downscale via Q15 Triangle filter, and encode a cover image into
    /// a display-ready `WRG8` [`PreparedGray8`] completely off the UI thread.
    pub fn prepare_cover_gray8(
        bytes: &[u8],
        max_width: u32,
        max_height: u32,
    ) -> Result<PreparedGray8> {
        ensure!(max_width > 0 && max_height > 0, "invalid thumbnail bounds");
        let (src_w, src_h, src_pixels) = decode_to_gray8_bounded(bytes)?;
        let (out_w, out_h) = fit_dimensions(src_w, src_h, max_width, max_height);
        let final_pixels = if out_w == src_w && out_h == src_h {
            src_pixels
        } else {
            resize_gray_triangle_q15(
                &src_pixels,
                src_w,
                src_h,
                SourceRect::full(src_w, src_h),
                out_w,
                out_h,
            )
            .context("resize cover thumbnail")?
        };
        let encoded = encode_wrg8(out_w, out_h, &final_pixels);
        let grayscale = GrayFrame::from_raw(out_w, out_h, final_pixels)
            .context("construct cover grayscale image")?;
        Ok(PreparedGray8 { encoded, grayscale })
    }

    /// Decode, center-crop to exact `target_width:target_height` aspect ratio
    /// (`ImageFit::Cover`), Q15-Triangle-resize to exact `(target_width, target_height)`,
    /// and encode as `WRG8` off the UI thread so shelf cover rendering hits the
    /// 1:1 row `memcpy` fast path with zero per-frame UI-thread resampling.
    pub fn prepare_cover_gray8_exact(
        bytes: &[u8],
        target_width: u32,
        target_height: u32,
    ) -> Result<PreparedGray8> {
        ensure!(
            target_width > 0 && target_height > 0,
            "invalid thumbnail bounds"
        );
        let (src_w, src_h, src_pixels) = decode_to_gray8_bounded(bytes)?;
        let crop = cover_center_crop(src_w, src_h, target_width, target_height);
        let final_pixels = if crop.x == 0
            && crop.y == 0
            && crop.width == target_width
            && crop.height == target_height
            && src_w == target_width
            && src_h == target_height
        {
            src_pixels
        } else {
            resize_gray_triangle_q15(
                &src_pixels,
                src_w,
                src_h,
                crop,
                target_width,
                target_height,
            )
            .context("resize cover thumbnail")?
        };
        let encoded = encode_wrg8(target_width, target_height, &final_pixels);
        let grayscale = GrayFrame::from_raw(target_width, target_height, final_pixels)
            .context("construct cover grayscale image")?;
        Ok(PreparedGray8 { encoded, grayscale })
    }

    /// Atomically persist a pre-decoded `WRG8` thumbnail and evict oldest files
    /// when the cache budget is exceeded.
    pub fn put_prepared_gray8(&self, key: &str, prepared: &PreparedGray8) -> Result<PathBuf> {
        ensure!(!key.trim().is_empty(), "cache key cannot be empty");
        let name = cache_filename(key);
        let path = self
            .disk
            .write_bytes(&name, &prepared.encoded)
            .context("write WRG8 cache entry")?;
        let mut req = MaintenanceRequest::default();
        req.protected.insert(name);
        let _ = self.disk.maintain(&req);
        Ok(path)
    }

    /// Look up a cached entry by `key`, returning its path on disk if present
    /// and valid.
    pub fn get(&self, key: &str) -> Result<Option<PathBuf>> {
        if key.trim().is_empty() {
            return Ok(None);
        }
        let path = self.disk.root().join(cache_filename(key));
        match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() && meta.len() > 0 => {
                Ok(Some(path))
            }
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageEncoder;

    fn sample_png(w: u32, h: u32) -> Vec<u8> {
        let mut pixels = vec![0u8; (w * h) as usize];
        for y in 0..h {
            for x in 0..w {
                pixels[(y * w + x) as usize] = ((x * 5 + y * 3) & 0xFF) as u8;
            }
        }
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out)
            .write_image(&pixels, w, h, image::ExtendedColorType::L8)
            .unwrap();
        out
    }

    #[test]
    fn prepare_store_reload_and_evict_wrg8_covers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let png = sample_png(240, 320);
        let prepared = FileCache::prepare_cover_gray8(&png, 120, 160)?;
        assert_eq!(prepared.grayscale.dimensions(), (120, 160));

        let cache = FileCache::open_deferred_maintenance(dir.path(), 64 * 1024)?;
        let written = cache.put_prepared_gray8("cover-gray8:b1", &prepared)?;
        assert_eq!(cache.get("cover-gray8:b1")?, Some(written.clone()));

        let raw = fs::read(&written)?;
        let (w, h, pixels) = decode_gray8_raw(&raw, (512, 512)).expect("valid WRG8");
        assert_eq!((w, h), (120, 160));
        assert_eq!(pixels, prepared.into_gray().as_raw().as_slice());

        // Tight budget triggers LRU eviction of older covers while keeping the newest.
        let tight = FileCache::open_deferred_maintenance(dir.path(), 20_000)?;
        let p2 = FileCache::prepare_cover_gray8(&png, 120, 160)?;
        tight.put_prepared_gray8("cover-gray8:b2", &p2)?;
        assert!(tight.get("cover-gray8:b2")?.is_some());
        assert!(tight.get("cover-gray8:b1")?.is_none());
        Ok(())
    }

    #[test]
    fn decode_gray8_raw_rejects_corrupt_and_oversized_headers() {
        assert!(decode_gray8_raw(b"NOPE", (512, 512)).is_none());
        let bad = encode_wrg8(0, 10, &[]);
        assert!(decode_gray8_raw(&bad, (512, 512)).is_none());
        let truncated = &encode_wrg8(10, 10, &[0u8; 100])[..50];
        assert!(decode_gray8_raw(truncated, (512, 512)).is_none());
        let oversized = encode_wrg8(10, 10, &[0u8; 100]);
        assert!(decode_gray8_raw(&oversized, (8, 8)).is_none());
    }
}

//! Byte-bounded LRU cover image cache, off-UI-thread `kindle-imaging` / `WRG8`
//! cover & inline-image decoders, and crisp monochrome QR code generator
//! producing `kindle_eink_ui::GrayImageRef` handles for O(1) tile-hashed
//! rendering.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use kindle_eink_ui::{GrayImageRef, SurfaceClass, render_qr_image_gray8};
use kindle_hw::weighted_lru::{OversizePolicy, WeightedLru};
use kindle_hw::{MemoryDomain, MemoryGovernor};
use kindle_imaging::decode_scheduler::{
    check_decode_cancelled, decode_permit, with_background_decode,
};
use kindle_imaging::{
    ImageAdmissionLimits, SourceRect, decode_jpeg_direct_luma, decode_png_any_luma_with_cancel,
    decode_webp_direct_luma, resize_gray_triangle_q15,
};
use qrcode::{Color, QrCode};

use crate::cache::{FileCache, decode_gray8_raw};

pub const MAX_COVER_DIM: u32 = 1024;
/// Exact physical size of shelf cover cards (`150 x 200` logical at `scale = 2`
/// on both KSC and KPW6) so `surface.blit_image` hits the 1:1 row `memcpy` fast path.
pub const COVER_TARGET_W: u32 = 300;
pub const COVER_TARGET_H: u32 = 400;
const MAX_COVER_FILE_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_COVER_LRU_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_COVER_LRU_ENTRIES: usize = 128;
const NEGATIVE_ENTRY_WEIGHT_BYTES: usize = 64;

fn cover_entry_weight(image: &Option<GrayImageRef>) -> usize {
    match image {
        Some(img) => (img.width as usize)
            .saturating_mul(img.height as usize)
            .max(NEGATIVE_ENTRY_WEIGHT_BYTES),
        None => NEGATIVE_ENTRY_WEIGHT_BYTES,
    }
}

/// Decode raw image bytes (WRG8, JPEG, WebP, PNG, or GIF) directly into an
/// E-ink `GrayImageRef` bounded to `max_w x max_h` via `kindle-imaging`.
///
/// Always call this off the UI thread (e.g. inside `BackendWorker`'s blocking pool).
pub fn decode_gray_image_off_thread(
    bytes: &[u8],
    max_w: u32,
    max_h: u32,
    generation: u64,
) -> Option<GrayImageRef> {
    if bytes.is_empty() || bytes.len() > MAX_COVER_FILE_BYTES || max_w == 0 || max_h == 0 {
        return None;
    }
    if check_decode_cancelled().is_err() {
        return None;
    }
    let _permit = decode_permit().ok()?;

    // Fast path: pre-decoded WRG8 8bpp raw grayscale payload.
    if let Some((w, h, pixels)) = decode_gray8_raw(bytes, (MAX_COVER_DIM, MAX_COVER_DIM)) {
        if w <= max_w && h <= max_h {
            return Some(GrayImageRef::new(
                Arc::from(pixels),
                w,
                h,
                generation,
                SurfaceClass::PhotoRaw,
            ));
        }
        return resize_and_wrap_gray(pixels, w, h, max_w, max_h, generation);
    }

    // Fast direct-luma decoders in kindle-imaging (avoids full RGB expansion).
    const MAX_DECODE_DIM: usize = 8192;
    const MAX_DECODE_BYTES: usize = 64 * 1024 * 1024;
    let (raw_pixels, w, h) = if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let (w, h, pixels) =
            decode_jpeg_direct_luma(bytes, MAX_DECODE_DIM, MAX_DECODE_DIM, MAX_DECODE_BYTES)
                .ok()??;
        (pixels, w, h)
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let (w, h, pixels) =
            decode_webp_direct_luma(bytes, MAX_DECODE_DIM, MAX_DECODE_DIM, MAX_DECODE_BYTES)
                .ok()??;
        (pixels, w, h)
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let limits = ImageAdmissionLimits {
            max_encoded_bytes: MAX_COVER_FILE_BYTES,
            max_width: MAX_DECODE_DIM as u32,
            max_height: MAX_DECODE_DIM as u32,
            max_pixels: MAX_DECODE_BYTES as u64,
            max_decoded_bytes: MAX_DECODE_BYTES,
        };
        let (w, h, pixels) =
            decode_png_any_luma_with_cancel(bytes, limits, None, || check_decode_cancelled().is_err())
                .ok()?;
        (pixels, w, h)
    } else {
        return None;
    };

    if w == 0 || h == 0 || w > 8192 || h > 8192 {
        return None;
    }

    if w <= max_w && h <= max_h {
        return Some(GrayImageRef::from_vec(
            raw_pixels,
            w,
            h,
            generation,
            SurfaceClass::PhotoRaw,
        ));
    }

    resize_and_wrap_gray(&raw_pixels, w, h, max_w, max_h, generation)
}

fn resize_and_wrap_gray(
    pixels: &[u8],
    src_w: u32,
    src_h: u32,
    max_w: u32,
    max_h: u32,
    generation: u64,
) -> Option<GrayImageRef> {
    let sw = u64::from(src_w.max(1));
    let sh = u64::from(src_h.max(1));
    let mw = u64::from(max_w);
    let mh = u64::from(max_h);
    let (out_w, out_h) = if sw * mh >= sh * mw {
        let h = ((sh * mw + sw / 2) / sw).clamp(1, mh) as u32;
        (max_w, h)
    } else {
        let w = ((sw * mh + sh / 2) / sh).clamp(1, mw) as u32;
        (w, max_h)
    };
    let resized = resize_gray_triangle_q15(
        pixels,
        src_w,
        src_h,
        SourceRect::full(src_w, src_h),
        out_w,
        out_h,
    )
    .ok()?;
    Some(GrayImageRef::from_vec(
        resized,
        out_w,
        out_h,
        generation,
        SurfaceClass::PhotoRaw,
    ))
}

/// Decode raw image bytes into an exact `target_w x target_h` center-cropped
/// (`ImageFit::Cover`) `GrayImageRef` off the UI thread so shelf cards blit 1:1.
fn decode_exact_cover_off_thread(
    bytes: &[u8],
    target_w: u32,
    target_h: u32,
    generation: u64,
) -> Option<GrayImageRef> {
    if bytes.is_empty() || bytes.len() > MAX_COVER_FILE_BYTES || target_w == 0 || target_h == 0 {
        return None;
    }
    if check_decode_cancelled().is_err() {
        return None;
    }
    let _permit = decode_permit().ok()?;

    // Fast path: pre-cropped exact-size WRG8 payload (zero resize!).
    if let Some((w, h, pixels)) = decode_gray8_raw(bytes, (MAX_COVER_DIM, MAX_COVER_DIM)) {
        if w == target_w && h == target_h {
            return Some(GrayImageRef::new(
                Arc::from(pixels),
                w,
                h,
                generation,
                SurfaceClass::PhotoRaw,
            ));
        }
        return center_crop_and_resize_gray(pixels, w, h, target_w, target_h, generation);
    }

    let prepared = FileCache::prepare_cover_gray8_exact(bytes, target_w, target_h).ok()?;
    let grayscale = prepared.into_gray();
    let (w, h) = grayscale.dimensions();
    (w > 0 && h > 0).then(|| {
        GrayImageRef::from_vec(
            grayscale.into_raw(),
            w,
            h,
            generation,
            SurfaceClass::PhotoRaw,
        )
    })
}

fn center_crop_and_resize_gray(
    pixels: &[u8],
    src_w: u32,
    src_h: u32,
    target_w: u32,
    target_h: u32,
    generation: u64,
) -> Option<GrayImageRef> {
    let sw = u64::from(src_w.max(1));
    let sh = u64::from(src_h.max(1));
    let dw = u64::from(target_w);
    let dh = u64::from(target_h);
    let crop = if sw * dh > sh * dw {
        let cw = ((sh * dw + dh / 2) / dh).clamp(1, sw) as u32;
        SourceRect {
            x: (src_w.saturating_sub(cw)) / 2,
            y: 0,
            width: cw,
            height: src_h.max(1),
        }
    } else if sw * dh < sh * dw {
        let ch = ((sw * dh + dw / 2) / dw).clamp(1, sh) as u32;
        SourceRect {
            x: 0,
            y: (src_h.saturating_sub(ch)) / 2,
            width: src_w.max(1),
            height: ch,
        }
    } else {
        SourceRect::full(src_w.max(1), src_h.max(1))
    };
    let resized = resize_gray_triangle_q15(pixels, src_w, src_h, crop, target_w, target_h).ok()?;
    Some(GrayImageRef::from_vec(
        resized,
        target_w,
        target_h,
        generation,
        SurfaceClass::PhotoRaw,
    ))
}

/// Persist a downloaded cover as a pre-decoded `WRG8` thumbnail inside
/// `FileCache` and return the display-ready `GrayImageRef` completely off the UI
/// thread without re-reading the written cache file back from disk.
pub fn prepare_and_cache_cover_off_thread(
    cache_dir: &Path,
    book_id: &str,
    bytes: &[u8],
    generation: u64,
) -> Option<GrayImageRef> {
    if bytes.is_empty() || bytes.len() > MAX_COVER_FILE_BYTES {
        return None;
    }
    if let Ok(prepared) =
        FileCache::prepare_cover_gray8_exact(bytes, COVER_TARGET_W, COVER_TARGET_H)
    {
        if let Ok(cache) = FileCache::open_deferred_maintenance(cache_dir, 64 * 1024 * 1024) {
            let key = format!("cover-gray8-300x400:{book_id}");
            let _ = cache.put_prepared_gray8(&key, &prepared);
        }
        let grayscale = prepared.into_gray();
        let (w, h) = grayscale.dimensions();
        if w > 0 && h > 0 {
            return Some(GrayImageRef::from_vec(
                grayscale.into_raw(),
                w,
                h,
                generation,
                SurfaceClass::PhotoRaw,
            ));
        }
    }
    decode_exact_cover_off_thread(bytes, COVER_TARGET_W, COVER_TARGET_H, generation)
}

/// Probe `FileCache` (or a local filesystem cover path) and decode the cover
/// completely off the UI thread.
pub fn load_cached_cover_off_thread(
    cache_dir: &Path,
    book_id: &str,
    cover_url: &str,
    generation: u64,
) -> Option<GrayImageRef> {
    if let Ok(cache) = FileCache::open_deferred_maintenance(cache_dir, 64 * 1024 * 1024) {
        let exact_key = format!("cover-gray8-300x400:{book_id}");
        if let Ok(Some(path)) = cache.get(&exact_key)
            && let Ok(meta) = fs::metadata(&path)
            && meta.len() > 0
            && (meta.len() as usize) <= MAX_COVER_FILE_BYTES
            && let Ok(bytes) = fs::read(&path)
            && let Ok(Some(img)) = with_background_decode::<_, kindle_imaging::decode_scheduler::DecodeCancelled>(
                None,
                || {
                    Ok(decode_exact_cover_off_thread(
                        &bytes,
                        COVER_TARGET_W,
                        COVER_TARGET_H,
                        generation,
                    ))
                },
            )
        {
            return Some(img);
        }
        for key in [
            format!("cover-gray8:{book_id}"),
            format!("cover:{book_id}"),
            cover_url.to_owned(),
        ] {
            if key.is_empty() {
                continue;
            }
            if let Ok(Some(path)) = cache.get(&key)
                && let Ok(meta) = fs::metadata(&path)
                && meta.len() > 0
                && (meta.len() as usize) <= MAX_COVER_FILE_BYTES
                && let Ok(bytes) = fs::read(&path)
                && let Ok(Some(img)) = with_background_decode::<_, kindle_imaging::decode_scheduler::DecodeCancelled>(
                    None,
                    || {
                        Ok(decode_exact_cover_off_thread(
                            &bytes,
                            COVER_TARGET_W,
                            COVER_TARGET_H,
                            generation,
                        ))
                    },
                )
            {
                return Some(img);
            }
        }
    }
    if !cover_url.is_empty() && !cover_url.starts_with("http") {
        let local_path = Path::new(cover_url);
        if local_path.is_file()
            && let Ok(meta) = fs::metadata(local_path)
            && meta.len() > 0
            && (meta.len() as usize) <= MAX_COVER_FILE_BYTES
            && let Ok(bytes) = fs::read(local_path)
        {
            return with_background_decode::<_, kindle_imaging::decode_scheduler::DecodeCancelled>(
                None,
                || {
                    Ok(decode_exact_cover_off_thread(
                        &bytes,
                        COVER_TARGET_W,
                        COVER_TARGET_H,
                        generation,
                    ))
                },
            )
            .ok()
            .flatten();
        }
    }
    None
}

/// Byte-bounded in-memory cover `GrayImageRef` cache owned by the UI thread.
///
/// Disk I/O, JPEG/PNG/WebP decoding, resizing, and `WRG8` encoding are executed
/// off-thread by [`super::backend_worker::BackendWorker`] so the UI thread only
/// performs O(1) memory inserts and lookups.
pub struct CoverCache {
    loaded: WeightedLru<String, Option<GrayImageRef>>,
}

impl CoverCache {
    pub fn empty() -> Self {
        Self::for_device(false)
    }

    /// Construct a device-governed cover cache sized from [`MemoryGovernor`]'s
    /// `CoverCache` domain cap (16 MiB on 512 MiB KPW6, 32 MiB on 1 GiB Scribe).
    pub fn for_device(is_scribe: bool) -> Self {
        let governor = MemoryGovernor::for_device(is_scribe);
        let max_bytes = governor
            .domain_cap_bytes(MemoryDomain::CoverCache)
            .max(DEFAULT_COVER_LRU_BYTES);
        let max_entries = if is_scribe {
            DEFAULT_COVER_LRU_ENTRIES * 2
        } else {
            DEFAULT_COVER_LRU_ENTRIES
        };
        Self {
            loaded: WeightedLru::new(max_bytes, Some(max_entries)),
        }
    }

    /// Current retained pixel bytes across cached cover thumbnails.
    pub fn retained_bytes(&self) -> usize {
        self.loaded.total_bytes()
    }

    /// Number of cover entries currently resident in the LRU cache.
    pub fn len(&self) -> usize {
        self.loaded.len()
    }

    pub fn is_empty(&self) -> bool {
        self.loaded.is_empty()
    }

    /// Drop all in-memory decoded cover images (e.g. before honest benchmark runs).
    pub fn clear_memory(&mut self) {
        self.loaded.clear();
    }

    /// Look up a cached cover image for `book_id` if already resident (non-promoting).
    pub fn get_loaded(&self, book_id: &str) -> Option<GrayImageRef> {
        let key = book_id.to_owned();
        self.loaded.peek(&key).and_then(Clone::clone)
    }

    /// Return whether `book_id` has already been probed in memory (hit or miss).
    pub fn is_probed(&self, book_id: &str) -> bool {
        let key = book_id.to_owned();
        self.loaded.peek(&key).is_some()
    }

    /// Insert an already-prepared cover `GrayImageRef` received from the
    /// background worker (O(1), zero decoding on the UI thread).
    pub fn insert(&mut self, book_id: impl Into<String>, image: GrayImageRef) {
        let val = Some(image);
        let weight = cover_entry_weight(&val);
        let _ = self
            .loaded
            .insert(book_id.into(), val, weight, OversizePolicy::RemoveExisting);
    }

    /// Record a negative lookup result so absent covers are not re-probed every frame.
    pub fn mark_missing(&mut self, book_id: impl Into<String>) {
        let val: Option<GrayImageRef> = None;
        let weight = cover_entry_weight(&val);
        let _ = self
            .loaded
            .insert(book_id.into(), val, weight, OversizePolicy::RemoveExisting);
    }
}

/// Encode `payload` into a crisp binary-only Gray8 QR code [`GrayImageRef`]
/// using `qrcode` and `kindle_eink_ui::render_qr_image_gray8`.
pub fn build_qr_image(payload: &str, module_px: u32, generation: u64) -> Option<GrayImageRef> {
    let code = QrCode::new(payload.as_bytes()).ok()?;
    let side = code.width() as u32;
    let modules: Vec<bool> = code
        .into_colors()
        .into_iter()
        .map(|c| matches!(c, Color::Dark))
        .collect();
    render_qr_image_gray8(&modules, side, module_px.max(2), 3, generation).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageEncoder;

    #[test]
    fn prepare_and_cache_cover_returns_in_memory_wrg8_matching_cached_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut rgb = vec![0u8; 64 * 96 * 3];
        for y in 0..96usize {
            for x in 0..64usize {
                let idx = (y * 64 + x) * 3;
                let v = ((x * 3 + y * 2) % 256) as u8;
                rgb[idx] = v;
                rgb[idx + 1] = v;
                rgb[idx + 2] = v;
            }
        }
        let mut png_bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png_bytes)
            .write_image(&rgb, 64, 96, image::ExtendedColorType::Rgb8)
            .expect("encode png");

        let direct = prepare_and_cache_cover_off_thread(dir.path(), "book-42", &png_bytes, 11)
            .expect("prepared cover");
        let cached = load_cached_cover_off_thread(dir.path(), "book-42", "", 12)
            .expect("cached cover");

        assert_eq!(direct.width, cached.width);
        assert_eq!(direct.height, cached.height);
        assert_eq!(direct.pixels.as_ref(), cached.pixels.as_ref());
    }
}

//! Cover image cache and crisp monochrome QR code generator producing
//! `kindle_eink_ui::GrayImageRef` handles for O(1) tile-hashed rendering.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use kindle_eink_ui::{GrayImageRef, SurfaceClass};
use kindle_imaging::render_qr_matrix_gray8;
use qrcode::{Color, QrCode};

use crate::cache::{FileCache, decode_gray8_raw};

const MAX_COVER_DIM: u32 = 1024;
const MAX_COVER_FILE_BYTES: usize = 4 * 1024 * 1024;

/// In-memory cover `GrayImageRef` cache backed by `weread`'s `FileCache`.
pub struct CoverCache {
    file_cache: Option<FileCache>,
    loaded: HashMap<String, Option<GrayImageRef>>,
    next_generation: u64,
}

impl CoverCache {
    pub fn open(data_dir: &Path) -> Self {
        let cache_dir = data_dir.join("covers");
        let file_cache = FileCache::open_deferred_maintenance(&cache_dir, 64 * 1024 * 1024).ok();
        Self {
            file_cache,
            loaded: HashMap::new(),
            next_generation: 1,
        }
    }

    pub fn empty() -> Self {
        Self {
            file_cache: None,
            loaded: HashMap::new(),
            next_generation: 1,
        }
    }

    /// Look up a cached cover image for `book_id` / `cover_url` if already loaded.
    pub fn get_loaded(&self, book_id: &str) -> Option<GrayImageRef> {
        self.loaded.get(book_id).and_then(Clone::clone)
    }

    /// Ensure the cover for `(book_id, cover_url)` is decoded from disk if present
    /// in `FileCache` or as a local file path, returning the cached `GrayImageRef`.
    pub fn load_or_get(&mut self, book_id: &str, cover_url: &str) -> Option<GrayImageRef> {
        if let Some(existing) = self.loaded.get(book_id) {
            return existing.clone();
        }
        let decoded = self.try_load_from_disk(book_id, cover_url);
        self.loaded.insert(book_id.to_owned(), decoded.clone());
        decoded
    }

    /// Insert an already-prepared cover `GrayImageRef` (useful for tests or
    /// local imports).
    pub fn insert(&mut self, book_id: impl Into<String>, image: GrayImageRef) {
        self.loaded.insert(book_id.into(), Some(image));
    }

    fn try_load_from_disk(&mut self, book_id: &str, cover_url: &str) -> Option<GrayImageRef> {
        let mut candidate_paths = Vec::new();
        if let Some(cache) = &self.file_cache {
            for key in [
                format!("cover-gray8:{book_id}"),
                format!("cover:{book_id}"),
                cover_url.to_owned(),
            ] {
                if key.is_empty() {
                    continue;
                }
                if let Ok(Some(path)) = cache.get(&key) {
                    candidate_paths.push(path);
                }
            }
        }
        for path in candidate_paths {
            if let Some(img) = self.decode_cover_file(&path) {
                return Some(img);
            }
        }
        if !cover_url.is_empty() && !cover_url.starts_with("http") {
            let local_path = Path::new(cover_url);
            if local_path.is_file() {
                return self.decode_cover_file(local_path);
            }
        }
        None
    }

    fn decode_cover_file(&mut self, path: &Path) -> Option<GrayImageRef> {
        let meta = fs::metadata(path).ok()?;
        if meta.len() == 0 || meta.len() as usize > MAX_COVER_FILE_BYTES {
            return None;
        }
        let bytes = fs::read(path).ok()?;
        if let Some((w, h, pixels)) = decode_gray8_raw(&bytes, (MAX_COVER_DIM, MAX_COVER_DIM)) {
            let generation = self.bump_generation();
            return Some(GrayImageRef::new(
                Arc::from(pixels),
                w,
                h,
                generation,
                SurfaceClass::PhotoRaw,
            ));
        }
        let dyn_img = image::load_from_memory(&bytes).ok()?;
        let luma = dyn_img.to_luma8();
        let (w, h) = luma.dimensions();
        if w == 0 || h == 0 || w > MAX_COVER_DIM || h > MAX_COVER_DIM {
            return None;
        }
        let generation = self.bump_generation();
        Some(GrayImageRef::from_vec(
            luma.into_raw(),
            w,
            h,
            generation,
            SurfaceClass::PhotoRaw,
        ))
    }

    fn bump_generation(&mut self) -> u64 {
        let generation = self.next_generation;
        self.next_generation = self.next_generation.saturating_add(1);
        generation
    }
}

/// Encode `payload` into a crisp binary-only Gray8 QR code [`GrayImageRef`]
/// using `qrcode` and `kindle_imaging::render_qr_matrix_gray8`.
pub fn build_qr_image(payload: &str, module_px: u32, generation: u64) -> Option<GrayImageRef> {
    let code = QrCode::new(payload.as_bytes()).ok()?;
    let side = code.width() as u32;
    let modules: Vec<bool> = code
        .into_colors()
        .into_iter()
        .map(|c| matches!(c, Color::Dark))
        .collect();
    let (pixels, out_side) = render_qr_matrix_gray8(&modules, side, module_px.max(2), 3).ok()?;
    Some(GrayImageRef::from_vec(
        pixels,
        out_side,
        out_side,
        generation,
        SurfaceClass::Binary,
    ))
}

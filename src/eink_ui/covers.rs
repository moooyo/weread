//! Byte-bounded LRU cover image cache and crisp monochrome QR code generator
//! producing `kindle_eink_ui::GrayImageRef` handles for O(1) tile-hashed
//! rendering.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use kindle_eink_ui::{GrayImageRef, SurfaceClass, render_qr_image_gray8};
use kindle_hw::weighted_lru::{OversizePolicy, WeightedLru};
use qrcode::{Color, QrCode};

use crate::cache::{FileCache, decode_gray8_raw};

const MAX_COVER_DIM: u32 = 1024;
const MAX_COVER_FILE_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_COVER_LRU_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_COVER_LRU_ENTRIES: usize = 64;
const NEGATIVE_ENTRY_WEIGHT_BYTES: usize = 64;

fn cover_entry_weight(image: &Option<GrayImageRef>) -> usize {
    match image {
        Some(img) => (img.width as usize)
            .saturating_mul(img.height as usize)
            .max(NEGATIVE_ENTRY_WEIGHT_BYTES),
        None => NEGATIVE_ENTRY_WEIGHT_BYTES,
    }
}

/// Byte-bounded in-memory cover `GrayImageRef` cache backed by `weread`'s `FileCache`.
pub struct CoverCache {
    file_cache: Option<FileCache>,
    loaded: WeightedLru<String, Option<GrayImageRef>>,
    next_generation: u64,
}

impl CoverCache {
    pub fn open(data_dir: &Path) -> Self {
        let cache_dir = data_dir.join("covers");
        let file_cache = FileCache::open_deferred_maintenance(&cache_dir, 64 * 1024 * 1024).ok();
        Self {
            file_cache,
            loaded: WeightedLru::new(DEFAULT_COVER_LRU_BYTES, Some(DEFAULT_COVER_LRU_ENTRIES)),
            next_generation: 1,
        }
    }

    pub fn empty() -> Self {
        Self {
            file_cache: None,
            loaded: WeightedLru::new(DEFAULT_COVER_LRU_BYTES, Some(DEFAULT_COVER_LRU_ENTRIES)),
            next_generation: 1,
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

    /// Ensure the cover for `(book_id, cover_url)` is decoded from disk if present
    /// in `FileCache` or as a local file path, returning the cached `GrayImageRef`.
    pub fn load_or_get(&mut self, book_id: &str, cover_url: &str) -> Option<GrayImageRef> {
        let key = book_id.to_owned();
        if let Some(existing) = self.loaded.get(&key) {
            return existing.clone();
        }
        let decoded = self.try_load_from_disk(book_id, cover_url);
        let weight = cover_entry_weight(&decoded);
        let _ = self.loaded.insert(
            key,
            decoded.clone(),
            weight,
            OversizePolicy::RemoveExisting,
        );
        decoded
    }

    /// Insert an already-prepared cover `GrayImageRef` (useful for tests or
    /// local imports).
    pub fn insert(&mut self, book_id: impl Into<String>, image: GrayImageRef) {
        let val = Some(image);
        let weight = cover_entry_weight(&val);
        let _ = self
            .loaded
            .insert(book_id.into(), val, weight, OversizePolicy::RemoveExisting);
    }

    /// Decode and cache raw image bytes fetched asynchronously from the network,
    /// persisting a pre-decoded 8bpp thumbnail into `FileCache` when available.
    pub fn store_downloaded_bytes(&mut self, book_id: &str, bytes: &[u8]) -> Option<GrayImageRef> {
        if bytes.is_empty() || bytes.len() > MAX_COVER_FILE_BYTES {
            return None;
        }
        if let Some(cache) = &self.file_cache {
            let key = format!("cover-gray8:{book_id}");
            if let Ok(path) = cache.put_cover_gray8(&key, bytes, 240, 340)
                && let Some(img) = self.decode_cover_file(&path)
            {
                self.insert(book_id.to_owned(), img.clone());
                return Some(img);
            }
        }
        let decoded = self.decode_cover_bytes(bytes)?;
        self.insert(book_id.to_owned(), decoded.clone());
        Some(decoded)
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
        self.decode_cover_bytes(&bytes)
    }

    fn decode_cover_bytes(&mut self, bytes: &[u8]) -> Option<GrayImageRef> {
        if let Some((w, h, pixels)) = decode_gray8_raw(bytes, (MAX_COVER_DIM, MAX_COVER_DIM)) {
            let generation = self.bump_generation();
            return Some(GrayImageRef::new(
                Arc::from(pixels),
                w,
                h,
                generation,
                SurfaceClass::PhotoRaw,
            ));
        }
        let dyn_img = image::load_from_memory(bytes).ok()?;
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

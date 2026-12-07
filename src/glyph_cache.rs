//! Bounded, CRC32-checked persistent cache of first-screen vector glyph alpha maps.
//!
//! Delegates format encoding, decoding, CRC32 verification, and bounds checks to
//! `slint_backend_kindle::glyph_cache`, keeping only the thin `SoftwareRenderer`
//! integration and atomic persistence wrapper here.

#[cfg(all(target_os = "linux", feature = "kindle"))]
mod kindle_impl {
    use std::path::Path;

    use anyhow::Result;
    pub use slint_backend_kindle::glyph_cache::{
        MAX_CACHED_ALPHA_BYTES, MAX_CACHED_ENTRIES, OwnedGlyphRecord, compute_fingerprint,
        decode_glyph_cache, encode_glyph_cache,
    };

    /// Load a verified startup glyph cache file into Slint's thread-local software glyph cache.
    /// Returns `Some(loaded_count)` if a valid cache file was loaded, or `None` on miss/invalid file.
    pub fn load_into_renderer(
        path: &Path,
        expected_fingerprint: &[u8; 16],
        font_blob_ids: &[u64],
    ) -> Option<usize> {
        let bytes = slint_backend_kindle::glyph_cache::read_glyph_cache_file(path)?;
        let records = decode_glyph_cache(&bytes, expected_fingerprint, font_blob_ids.len())?;
        let loaded =
            slint::platform::software_renderer::SoftwareRenderer::load_cached_glyphs(
                font_blob_ids,
                &records,
            );
        Some(loaded)
    }

    /// Persist the first-frame startup glyphs atomically when any startup glyph missed
    /// the cache (or the file does not exist yet).
    pub fn save_from_renderer_if_needed(
        path: &Path,
        fingerprint: &[u8; 16],
        font_blob_ids: &[u64],
        loaded_from_disk: bool,
    ) -> Result<bool> {
        let (entries, misses) =
            slint::platform::software_renderer::SoftwareRenderer::snapshot_cached_glyphs(
                font_blob_ids,
                MAX_CACHED_ENTRIES,
                MAX_CACHED_ALPHA_BYTES,
            );
        if entries.is_empty() || (loaded_from_disk && misses == 0) {
            return Ok(false);
        }
        let encoded = encode_glyph_cache(fingerprint, &entries)?;
        kindle_hw::storage_io::write_file_atomic(path, &encoded, 0o600, false)?;
        Ok(true)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::fs;

        #[test]
        fn renderer_load_and_snapshot_roundtrip_on_disk() -> Result<()> {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("glyph-cache.bin");
            let fp = compute_fingerprint("s0:s1:s2", "scribe", 2.0);
            let blob_ids = [10_001u64, 10_002u64, 10_003u64];
            let sample: Vec<OwnedGlyphRecord> = vec![
                (0, 0, 28, 123, -2, 22, 4, 3, vec![17; 12]),
                (2, 0, 42, 456, 1, 31, 2, 5, vec![255; 10]),
            ];
            fs::write(&path, encode_glyph_cache(&fp, &sample)?)?;

            let loaded = load_into_renderer(&path, &fp, &blob_ids);
            assert_eq!(loaded, Some(2));
            // No misses occurred since load, so save is a no-op when already loaded from disk.
            assert!(!save_from_renderer_if_needed(&path, &fp, &blob_ids, true)?);

            // Save to a fresh path writes atomically and round-trips identically.
            let copy = dir.path().join("glyph-cache-copy.bin");
            assert!(save_from_renderer_if_needed(&copy, &fp, &blob_ids, false)?);
            let raw = fs::read(&copy)?;
            let decoded =
                decode_glyph_cache(&raw, &fp, blob_ids.len()).expect("valid saved cache");
            assert_eq!(decoded.len(), 2);
            Ok(())
        }
    }
}

#[cfg(all(target_os = "linux", feature = "kindle"))]
pub use kindle_impl::*;

#[cfg(not(all(target_os = "linux", feature = "kindle")))]
mod desktop_stub {
    use std::path::Path;

    use anyhow::Result;

    pub fn compute_fingerprint(_font_digests: &str, _profile: &str, _scale_factor: f32) -> [u8; 16] {
        [0; 16]
    }

    pub fn load_into_renderer(
        _path: &Path,
        _expected_fingerprint: &[u8; 16],
        _font_blob_ids: &[u64],
    ) -> Option<usize> {
        None
    }

    #[allow(dead_code)]
    pub fn save_from_renderer_if_needed(
        _path: &Path,
        _fingerprint: &[u8; 16],
        _font_blob_ids: &[u64],
        _loaded_from_disk: bool,
    ) -> Result<bool> {
        Ok(false)
    }
}

#[cfg(not(all(target_os = "linux", feature = "kindle")))]
pub use desktop_stub::*;

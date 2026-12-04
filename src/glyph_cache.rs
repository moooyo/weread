//! Bounded, CRC32-checked persistent cache of first-screen vector glyph alpha maps.
//!
//! Pre-populating Slint's thread-local software glyph cache from a single sequential
//! file avoids cold CFF charstring page faults and outline rasterization on startup.

use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};

const MAGIC: &[u8; 4] = b"WRGC";
const FORMAT_VERSION: u32 = 2;
const FINGERPRINT_LEN: usize = 16;
const HEADER_LEN: usize = 4 + 4 + FINGERPRINT_LEN + 4; // magic + version + fingerprint + count
const ENTRY_HEADER_LEN: usize = 20; // u8 slot + u8 pad + u16 index + i16 px + u16 gid + i16 left + i16 top + u16 w + u16 h + u32 len
const FOOTER_LEN: usize = 4; // IEEE CRC32 over header + entries

pub const MAX_CACHED_ENTRIES: usize = 640;
pub const MAX_CACHED_ALPHA_BYTES: usize = 512 * 1024;
const MAX_CACHE_FILE_BYTES: usize = 1024 * 1024;
const MAX_GLYPH_EDGE: u16 = 512;

/// Tuple format matching `SoftwareRenderer::load_cached_glyphs` / `snapshot_cached_glyphs`.
pub type OwnedGlyphRecord = (u8, u16, i16, u16, i16, i16, u16, u16, Vec<u8>);

fn fnv1a_128_update(mut hash: u128, bytes: &[u8]) -> u128 {
    const PRIME: u128 = 0x00000000_01000000_00000000_0000013b;
    for &byte in bytes {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

fn crc32_checksum(bytes: &[u8]) -> [u8; 4] {
    let mut crc = flate2::Crc::new();
    crc.update(bytes);
    crc.sum().to_le_bytes()
}

pub fn compute_fingerprint(font_digests: &str, profile: &str, scale_factor: f32) -> [u8; 16] {
    const OFFSET_BASIS: u128 = 0x6c62272e_07bb0142_62b82175_6295c58d;
    let mut hash = OFFSET_BASIS;
    hash = fnv1a_128_update(hash, MAGIC);
    hash = fnv1a_128_update(hash, &FORMAT_VERSION.to_le_bytes());
    hash = fnv1a_128_update(hash, &(font_digests.len() as u64).to_le_bytes());
    hash = fnv1a_128_update(hash, font_digests.as_bytes());
    hash = fnv1a_128_update(hash, &(profile.len() as u64).to_le_bytes());
    hash = fnv1a_128_update(hash, profile.as_bytes());
    hash = fnv1a_128_update(hash, &scale_factor.to_bits().to_le_bytes());
    hash.to_le_bytes()
}

pub fn encode_glyph_cache(fingerprint: &[u8; 16], entries: &[OwnedGlyphRecord]) -> Result<Vec<u8>> {
    ensure!(
        entries.len() <= MAX_CACHED_ENTRIES,
        "glyph cache entry count exceeds limit"
    );
    let mut alpha_total = 0usize;
    for &(_, _, pixel_size, glyph_id, _, _, width, height, ref alpha) in entries {
        ensure!(pixel_size > 0 && glyph_id != 0, "invalid glyph key");
        ensure!(
            width <= MAX_GLYPH_EDGE && height <= MAX_GLYPH_EDGE,
            "glyph dimensions exceed limit"
        );
        let expected = (width as usize)
            .checked_mul(height as usize)
            .context("glyph alpha size overflow")?;
        ensure!(alpha.len() == expected, "glyph alpha length mismatch");
        alpha_total = alpha_total
            .checked_add(expected)
            .context("glyph cache alpha byte overflow")?;
    }
    ensure!(
        alpha_total <= MAX_CACHED_ALPHA_BYTES,
        "glyph cache alpha payload exceeds limit"
    );

    let total_len = HEADER_LEN + entries.len() * ENTRY_HEADER_LEN + alpha_total + FOOTER_LEN;
    ensure!(
        total_len <= MAX_CACHE_FILE_BYTES,
        "glyph cache file exceeds size limit"
    );

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(fingerprint);
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for &(font_slot, font_index, pixel_size, glyph_id, left, top, width, height, ref alpha) in
        entries
    {
        out.push(font_slot);
        out.push(0);
        out.extend_from_slice(&font_index.to_le_bytes());
        out.extend_from_slice(&pixel_size.to_le_bytes());
        out.extend_from_slice(&glyph_id.to_le_bytes());
        out.extend_from_slice(&left.to_le_bytes());
        out.extend_from_slice(&top.to_le_bytes());
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.extend_from_slice(&(alpha.len() as u32).to_le_bytes());
        out.extend_from_slice(alpha);
    }
    let checksum = crc32_checksum(&out);
    out.extend_from_slice(&checksum);
    Ok(out)
}

pub fn decode_glyph_cache<'a>(
    bytes: &'a [u8],
    expected_fingerprint: &[u8; 16],
    slot_count: usize,
) -> Option<Vec<(u8, u16, i16, u16, i16, i16, u16, u16, &'a [u8])>> {
    if bytes.len() < HEADER_LEN + FOOTER_LEN || bytes.len() > MAX_CACHE_FILE_BYTES {
        return None;
    }
    let (body, footer) = bytes.split_at(bytes.len() - FOOTER_LEN);
    if &body[..4] != MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(body[4..8].try_into().ok()?);
    if version != FORMAT_VERSION || &body[8..8 + FINGERPRINT_LEN] != expected_fingerprint {
        return None;
    }
    if footer != crc32_checksum(body).as_slice() {
        return None;
    }
    let count =
        u32::from_le_bytes(body[8 + FINGERPRINT_LEN..HEADER_LEN].try_into().ok()?) as usize;
    if count > MAX_CACHED_ENTRIES {
        return None;
    }

    let mut cursor = HEADER_LEN;
    let mut alpha_total = 0usize;
    let mut records = Vec::with_capacity(count);
    for _ in 0..count {
        if body.len().saturating_sub(cursor) < ENTRY_HEADER_LEN {
            return None;
        }
        let font_slot = body[cursor];
        let reserved = body[cursor + 1];
        let font_index = u16::from_le_bytes(body[cursor + 2..cursor + 4].try_into().ok()?);
        let pixel_size = i16::from_le_bytes(body[cursor + 4..cursor + 6].try_into().ok()?);
        let glyph_id = u16::from_le_bytes(body[cursor + 6..cursor + 8].try_into().ok()?);
        let left = i16::from_le_bytes(body[cursor + 8..cursor + 10].try_into().ok()?);
        let top = i16::from_le_bytes(body[cursor + 10..cursor + 12].try_into().ok()?);
        let width = u16::from_le_bytes(body[cursor + 12..cursor + 14].try_into().ok()?);
        let height = u16::from_le_bytes(body[cursor + 14..cursor + 16].try_into().ok()?);
        let alpha_len = u32::from_le_bytes(body[cursor + 16..cursor + 20].try_into().ok()?) as usize;
        cursor += ENTRY_HEADER_LEN;

        if reserved != 0
            || usize::from(font_slot) >= slot_count
            || pixel_size <= 0
            || glyph_id == 0
            || width > MAX_GLYPH_EDGE
            || height > MAX_GLYPH_EDGE
        {
            return None;
        }
        let expected_len = (width as usize).checked_mul(height as usize)?;
        if alpha_len != expected_len || body.len().saturating_sub(cursor) < alpha_len {
            return None;
        }
        alpha_total = alpha_total.checked_add(alpha_len)?;
        if alpha_total > MAX_CACHED_ALPHA_BYTES {
            return None;
        }
        let alpha = &body[cursor..cursor + alpha_len];
        cursor += alpha_len;
        records.push((
            font_slot, font_index, pixel_size, glyph_id, left, top, width, height, alpha,
        ));
    }
    if cursor != body.len() {
        return None;
    }
    Some(records)
}

fn read_regular_bounded(path: &Path) -> Option<Vec<u8>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() as usize > MAX_CACHE_FILE_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    (&mut file)
        .take((MAX_CACHE_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_CACHE_FILE_BYTES {
        return None;
    }
    Some(bytes)
}

/// Load a verified startup glyph cache file into Slint's thread-local software glyph cache.
/// Returns `Some(loaded_count)` if a valid cache file was loaded, or `None` on miss/invalid file.
pub fn load_into_renderer(
    path: &Path,
    expected_fingerprint: &[u8; 16],
    font_blob_ids: &[u64],
) -> Option<usize> {
    let bytes = read_regular_bounded(path)?;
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
    let parent = path.parent().context("glyph cache path has no parent")?;
    let temp = parent.join(format!(".glyph-cache-{}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let write_result = (|| -> Result<()> {
        let mut file = options.open(&temp)?;
        file.write_all(&encoded)?;
        file.flush()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_roundtrip_and_rejection_cases() -> Result<()> {
        let fp = compute_fingerprint("abc:def:ghi", "scribe", 1.5);
        let entries: Vec<OwnedGlyphRecord> = vec![
            (0, 0, 24, 42, -1, 18, 3, 2, vec![10, 20, 30, 40, 50, 60]),
            (2, 0, 42, 99, 2, 30, 2, 2, vec![0, 128, 255, 64]),
            (1, 0, 18, 7, 0, 0, 0, 0, vec![]),
        ];
        let encoded = encode_glyph_cache(&fp, &entries)?;
        let decoded = decode_glyph_cache(&encoded, &fp, 3).expect("valid glyph cache");
        assert_eq!(decoded.len(), entries.len());
        for (actual, expected) in decoded.iter().zip(&entries) {
            assert_eq!(actual.0, expected.0);
            assert_eq!(actual.1, expected.1);
            assert_eq!(actual.2, expected.2);
            assert_eq!(actual.3, expected.3);
            assert_eq!(actual.4, expected.4);
            assert_eq!(actual.5, expected.5);
            assert_eq!(actual.6, expected.6);
            assert_eq!(actual.7, expected.7);
            assert_eq!(actual.8, expected.8.as_slice());
        }

        // Fingerprint mismatch rejects cleanly.
        let other_fp = compute_fingerprint("abc:def:ghi", "pw6", 1.5);
        assert!(decode_glyph_cache(&encoded, &other_fp, 3).is_none());

        // Single-bit corruption is caught by CRC32 footer.
        let mut corrupted = encoded.clone();
        corrupted[HEADER_LEN + 5] ^= 0x01;
        assert!(decode_glyph_cache(&corrupted, &fp, 3).is_none());

        // Out-of-range font slot rejects cleanly.
        assert!(decode_glyph_cache(&encoded, &fp, 2).is_none());

        // Truncated file rejects cleanly.
        assert!(decode_glyph_cache(&encoded[..encoded.len() - 1], &fp, 3).is_none());
        Ok(())
    }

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
        let decoded = decode_glyph_cache(&raw, &fp, blob_ids.len()).expect("valid saved cache");
        assert_eq!(decoded.len(), 2);
        Ok(())
    }
}

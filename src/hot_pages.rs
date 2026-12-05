//! Self-learning `mincore(2)` startup hot-page recorder (`hot-pages.v1`).
//!
//! Invoked immediately after the first application frame is presented and before
//! deferred cold assets (secondary fonts, network sync) load, this module inspects
//! resident 4 KiB pages of `/proc/self/exe` and records up to 12 MiB of sorted
//! file extents for `weread-launcher` to sequentially `pread(2)` on cold starts.

use anyhow::{Context, Result};
use std::path::Path;

pub const MAGIC: &[u8; 4] = b"WRHP";
pub const VERSION: u32 = 1;
pub const HEADER_BYTES: usize = 40;
pub const MAX_RECORDED_BYTES: usize = 12 * 1024 * 1024;
pub const MAX_EXTENTS: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExeIdentity {
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HotExtent {
    pub offset: u32,
    pub length: u32,
}

pub fn encode_hot_pages(identity: ExeIdentity, extents: &[HotExtent]) -> Vec<u8> {
    let count = extents.len().min(MAX_EXTENTS);
    let mut out = Vec::with_capacity(HEADER_BYTES + count * 8);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&identity.size.to_le_bytes());
    out.extend_from_slice(&identity.mtime_sec.to_le_bytes());
    out.extend_from_slice(&identity.mtime_nsec.to_le_bytes());
    out.extend_from_slice(&(count as u32).to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    for extent in &extents[..count] {
        out.extend_from_slice(&extent.offset.to_le_bytes());
        out.extend_from_slice(&extent.length.to_le_bytes());
    }
    out
}

pub fn decode_header(bytes: &[u8]) -> Option<(ExeIdentity, usize)> {
    if bytes.len() < HEADER_BYTES || &bytes[0..4] != MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    if version != VERSION {
        return None;
    }
    let size = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    let mtime_sec = i64::from_le_bytes(bytes[16..24].try_into().ok()?);
    let mtime_nsec = i64::from_le_bytes(bytes[24..32].try_into().ok()?);
    let count = u32::from_le_bytes(bytes[32..36].try_into().ok()?) as usize;
    if count > MAX_EXTENTS {
        return None;
    }
    Some((
        ExeIdentity {
            size,
            mtime_sec,
            mtime_nsec,
        },
        count,
    ))
}

/// Coalesce sorted resident page offsets into bounded contiguous file extents.
pub fn coalesce_pages(
    mut page_offsets: Vec<u64>,
    page_size: u64,
    exe_size: u64,
    max_bytes: usize,
) -> Vec<HotExtent> {
    if page_offsets.is_empty() || page_size == 0 || exe_size == 0 || max_bytes == 0 {
        return Vec::new();
    }
    page_offsets.sort_unstable();
    page_offsets.dedup();
    let max_file = exe_size.min(u32::MAX as u64);
    let mut extents: Vec<HotExtent> = Vec::new();
    let mut total_bytes: usize = 0;

    for offset in page_offsets {
        if offset >= max_file || total_bytes >= max_bytes {
            break;
        }
        let end = offset.saturating_add(page_size).min(max_file);
        let len = (end - offset) as usize;
        if len == 0 {
            continue;
        }
        let remaining = max_bytes - total_bytes;
        let take = len.min(remaining) as u32;
        if take == 0 {
            break;
        }
        let offset_u32 = offset as u32;
        if let Some(last) = extents.last_mut()
            && last.offset.checked_add(last.length) == Some(offset_u32)
        {
            last.length = last.length.saturating_add(take);
            total_bytes += take as usize;
            continue;
        }
        if extents.len() >= MAX_EXTENTS {
            break;
        }
        extents.push(HotExtent {
            offset: offset_u32,
            length: take,
        });
        total_bytes += take as usize;
    }
    extents
}

#[cfg(target_os = "linux")]
fn header_matches_file(path: &Path, identity: ExeIdentity) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0_u8; HEADER_BYTES];
    if file.read_exact(&mut buf).is_err() {
        return false;
    }
    matches!(decode_header(&buf), Some((existing, count)) if existing == identity && count > 0)
}

#[cfg(target_os = "linux")]
fn parse_maps_line(line: &str) -> Option<(usize, usize, u64, u64, u64)> {
    // Format: start-end perms offset dev_maj:dev_min inode [pathname]
    let mut parts = line.split_whitespace();
    let range = parts.next()?;
    let perms = parts.next()?;
    let offset_hex = parts.next()?;
    let dev_hex = parts.next()?;
    let inode_dec = parts.next()?;

    if !perms.starts_with('r') {
        return None;
    }
    let (start_hex, end_hex) = range.split_once('-')?;
    let start = usize::from_str_radix(start_hex, 16).ok()?;
    let end = usize::from_str_radix(end_hex, 16).ok()?;
    if end <= start {
        return None;
    }
    let file_offset = u64::from_str_radix(offset_hex, 16).ok()?;
    let (maj_hex, min_hex) = dev_hex.split_once(':')?;
    let major = u32::from_str_radix(maj_hex, 16).ok()?;
    let minor = u32::from_str_radix(min_hex, 16).ok()?;
    let dev = libc::makedev(major, minor) as u64;
    let inode = inode_dec.parse::<u64>().ok()?;
    Some((start, end, file_offset, dev, inode))
}

#[cfg(target_os = "linux")]
fn capture_self_hot_extents(
    exe_dev: u64,
    exe_ino: u64,
    exe_size: u64,
) -> Result<Vec<HotExtent>> {
    // SAFETY: `sysconf(_SC_PAGESIZE)` is a read-only POSIX query.
    let page_size_raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size = usize::try_from(page_size_raw)
        .ok()
        .filter(|&size| size > 0)
        .unwrap_or(4096);

    let maps = std::fs::read_to_string("/proc/self/maps").context("Read /proc/self/maps")?;
    let mut resident_offsets = Vec::new();
    let mut vec_buf: Vec<u8> = Vec::new();

    for line in maps.lines() {
        let Some((start, end, file_offset, dev, inode)) = parse_maps_line(line) else {
            continue;
        };
        if dev != exe_dev || inode != exe_ino || file_offset >= exe_size {
            continue;
        }
        let len = end - start;
        let pages = len.div_ceil(page_size);
        vec_buf.resize(pages, 0);
        // SAFETY: `(start, len)` is an active readable mapping from `/proc/self/maps`,
        // and `vec_buf` has at least `ceil(len / page_size)` writable bytes.
        let rc = unsafe { libc::mincore(start as *mut libc::c_void, len, vec_buf.as_mut_ptr()) };
        if rc != 0 {
            continue;
        }
        for (index, &state) in vec_buf.iter().enumerate() {
            if state & 1 != 0 {
                let offset = file_offset.saturating_add((index as u64) * (page_size as u64));
                if offset < exe_size {
                    resident_offsets.push(offset);
                }
            }
        }
    }

    Ok(coalesce_pages(
        resident_offsets,
        page_size as u64,
        exe_size,
        MAX_RECORDED_BYTES,
    ))
}

/// Capture and persist `/proc/self/exe` startup resident pages if the existing
/// `hot-pages.v1` file is missing or belongs to a different binary build.
#[cfg(target_os = "linux")]
pub fn record_self_if_needed(path: &Path) -> Result<bool> {
    use std::os::linux::fs::MetadataExt;

    let meta = std::fs::metadata("/proc/self/exe").context("Stat /proc/self/exe")?;
    let identity = ExeIdentity {
        size: meta.st_size(),
        mtime_sec: meta.st_mtime(),
        mtime_nsec: meta.st_mtime_nsec(),
    };
    if header_matches_file(path, identity) {
        return Ok(false);
    }
    let extents = capture_self_hot_extents(meta.st_dev(), meta.st_ino(), identity.size)?;
    if extents.is_empty() {
        return Ok(false);
    }
    let encoded = encode_hot_pages(identity, &extents);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("Create hot-pages directory")?;
    }
    let tmp = path.with_extension("v1.tmp");
    std::fs::write(&tmp, &encoded).context("Write temporary hot-pages file")?;
    std::fs::rename(&tmp, path).context("Commit hot-pages file")?;
    Ok(true)
}

#[cfg(not(target_os = "linux"))]
pub fn record_self_if_needed(_path: &Path) -> Result<bool> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hot_pages_header_roundtrip_and_coalescing_enforce_cap() {
        let id = ExeIdentity {
            size: 80 * 1024 * 1024,
            mtime_sec: 1_765_000_000,
            mtime_nsec: 123_456_789,
        };
        let extents = coalesce_pages(
            vec![8192, 0, 4096, 4096, 65536, 69632],
            4096,
            id.size,
            16384,
        );
        assert_eq!(
            extents,
            vec![
                HotExtent {
                    offset: 0,
                    length: 12288,
                },
                HotExtent {
                    offset: 65536,
                    length: 4096,
                },
            ]
        );
        let bytes = encode_hot_pages(id, &extents);
        assert_eq!(bytes.len(), HEADER_BYTES + 2 * 8);
        assert_eq!(decode_header(&bytes), Some((id, 2)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn record_self_captures_resident_extents_and_skips_when_fresh() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("hot-pages.v1");
        assert!(record_self_if_needed(&path)?);
        let raw = std::fs::read(&path)?;
        let (identity, count) = decode_header(&raw).expect("valid hot-pages.v1 header");
        assert!(identity.size > 0);
        assert!(count > 0);
        assert_eq!(raw.len(), HEADER_BYTES + count * 8);
        // Second call with unchanged binary must be a no-op.
        assert!(!record_self_if_needed(&path)?);
        Ok(())
    }
}

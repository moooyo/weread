//! Self-learning `mincore(2)` startup hot-page recorder (`KHOT0001`).
//!
//! Delegates recording, `r-xp` `.text` segment prioritization, cold-start
//! warm-cache gating, and FAT32 2-second mtime tolerance to the shared
//! `kindle-hot-pages` crate from `third_party/kindle-dev-kit`.

use anyhow::{Context, Result};
use std::path::Path;

pub use kindle_hot_pages::{
    DEFAULT_MAX_COLD_RESIDENT_PAGES, DEFAULT_MAX_HOT_BYTES, FAT32_MTIME_TOLERANCE_SEC, FileStamp,
    HOT_HEADER_BYTES, HOT_MAGIC, HOT_RUN_BYTES, HotPagesFile, HotRun, MAX_HOT_RUNS, RecordConfig,
    RecordOutcome, coalesce_runs, decode, encode,
};

fn record_self_with_config(path: &Path, config: &RecordConfig) -> Result<RecordOutcome> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("Create hot-pages directory")?;
    }
    kindle_hot_pages::record_current_exe(path, None, config).context("Record startup hot pages")
}

/// Capture and persist `/proc/self/exe` startup resident pages (`KHOT0001`) if
/// the existing `hot-pages.v1` file is missing or belongs to a different build.
pub fn record_self_if_needed(path: &Path) -> Result<bool> {
    let config = RecordConfig {
        fat32_tolerant: true,
        ..RecordConfig::default()
    };
    let outcome = record_self_with_config(path, &config)?;
    Ok(matches!(outcome, RecordOutcome::Recorded { .. }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn khot0001_roundtrip_and_coalescing_enforce_cap() {
        let stamp = FileStamp {
            size: 80 * 1024 * 1024,
            mtime_sec: 1_765_000_000,
            mtime_nsec: 123_456_789,
        };
        let runs = vec![
            HotRun {
                offset: 0,
                len: 4096,
            },
            HotRun {
                offset: 12288,
                len: 4096,
            },
            HotRun {
                offset: 81920,
                len: 4096,
            },
        ];
        let encoded = encode(stamp, 0, &runs);
        assert_eq!(&encoded[..8], HOT_MAGIC);
        assert_eq!(encoded.len(), HOT_HEADER_BYTES + 3 * HOT_RUN_BYTES);

        // FAT32 2-second quantization tolerance must accept +/-2s shift.
        let shifted = FileStamp {
            mtime_sec: stamp.mtime_sec + 2,
            mtime_nsec: 0,
            ..stamp
        };
        let parsed = decode(&encoded, Some(&shifted), true).expect("valid KHOT0001 payload");
        assert_eq!(parsed.runs, runs);

        let merged = coalesce_runs(parsed.runs, 32 * 1024, 20480);
        assert_eq!(merged, vec![(0, 16384), (81920, 4096)]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn record_self_captures_resident_extents_and_skips_when_fresh() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("hot-pages.v1");
        let config = RecordConfig {
            max_cold_resident_pages: usize::MAX,
            ..RecordConfig::default()
        };
        let first = record_self_with_config(&path, &config)?;
        assert!(matches!(first, RecordOutcome::Recorded { runs, .. } if runs > 0));
        let raw = std::fs::read(&path)?;
        let parsed = decode(&raw, None, true).expect("valid KHOT0001 hot-pages.v1");
        assert!(parsed.stamp.size > 0);
        assert!(!parsed.runs.is_empty());
        // Second call with unchanged binary must be a no-op.
        let second = record_self_with_config(&path, &config)?;
        assert_eq!(second, RecordOutcome::SkippedAlreadyCovered);
        Ok(())
    }
}

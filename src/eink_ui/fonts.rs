//! Shared-store font discovery and `MADV_RANDOM` memory-mapped font loading
//! for the zero-Slint `weread` native frontend.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kindle_eink_ui::{FallbackFont, FontFamily, FontRegistry, SkrifaFace};
use kindle_fonts::{DEFAULT_SHARED_ROOT, FONTS_SUBDIR, MmapSharedAsset, SharedAssetStore};
use kindle_text_layout::GlyphMeasurer;

/// Embedded lightweight startup CJK subset unpacked by `build.rs` so the
/// native binary remains self-contained without embedding multi-megabyte full
/// Noto weights. Full Noto faces are shared via `/var/local/kindle-shared`.
#[cfg_attr(target_os = "linux", unsafe(link_section = ".rodata.startup_hot"))]
static STARTUP_SANS_EMBEDDED: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/fonts/StartupSansSC-Regular.otf"));

/// Loaded font handles shared between `FontRegistry` (rasterization) and
/// `kindle_text_layout` (direct pagination measurement).
pub struct LoadedFonts {
    pub registry: FontRegistry,
    pub sans_measurer: Arc<dyn GlyphMeasurer + Send + Sync>,
    pub serif_measurer: Arc<dyn GlyphMeasurer + Send + Sync>,
    pub shared_store_root: PathBuf,
    pub sans_path: Option<PathBuf>,
    pub serif_path: Option<PathBuf>,
    pub font_fingerprint: u64,
    /// Keep `MAP_SHARED + MADV_RANDOM` handles pinned so page-cache sharing is
    /// guaranteed across processes sharing `/var/local/kindle-shared`.
    _shared_mappings: Vec<MmapSharedAsset>,
}

impl LoadedFonts {
    /// Create a zero-I/O fallback font set (ideal for fast unit tests).
    pub fn fallback_only(data_dir: &Path) -> Self {
        let fallback: Arc<dyn GlyphMeasurer + Send + Sync> = Arc::new(FallbackFont);
        Self {
            registry: FontRegistry::new_fallback(),
            sans_measurer: Arc::clone(&fallback),
            serif_measurer: fallback,
            shared_store_root: data_dir.join("shared-fonts"),
            sans_path: None,
            serif_path: None,
            font_fingerprint: 0,
            _shared_mappings: Vec::new(),
        }
    }

    /// Return the active `GlyphMeasurer` for `family`.
    pub fn measurer(&self, family: FontFamily) -> Arc<dyn GlyphMeasurer + Send + Sync> {
        match family {
            FontFamily::Sans => Arc::clone(&self.sans_measurer),
            FontFamily::Serif => Arc::clone(&self.serif_measurer),
        }
    }

    /// Human-readable description of the active Sans font source.
    pub fn source_label(&self) -> String {
        match &self.sans_path {
            Some(path) => path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("shared-font")
                .to_owned(),
            None => "FallbackFont".to_owned(),
        }
    }
}

/// Resolve and load Sans/Serif OpenType faces using [`SharedAssetStore`]
/// (`/var/local/kindle-shared`, falling back to `<data_dir>/shared-fonts`)
/// and [`MmapSharedAsset`] (`MADV_RANDOM`).
pub fn load_shared_fonts(data_dir: &Path) -> LoadedFonts {
    let store = select_shared_store(data_dir);
    let mut registry = FontRegistry::new_fallback();
    let mut mappings = Vec::new();

    let search_dirs = candidate_font_dirs(store.root(), data_dir);
    let (mut sans_path, mut serif_path) = find_sans_and_serif_single_pass(&search_dirs);

    // Promote user-provided fonts under `<data_dir>/fonts` into SharedAssetStore
    // so they benefit from OTTO fast-startup repacking and shared page cache.
    if let Some(ref p) = sans_path
        && p.starts_with(data_dir.join("fonts"))
        && let Some(promoted) = promote_to_shared_store(&store, p)
    {
        sans_path = Some(promoted);
    }
    if let Some(ref p) = serif_path
        && p.starts_with(data_dir.join("fonts"))
        && let Some(promoted) = promote_to_shared_store(&store, p)
    {
        serif_path = Some(promoted);
    }

    // If no external Sans font was found, install the lightweight startup subset
    // into SharedAssetStore (O(1) inode reuse if already present).
    if sans_path.is_none()
        && let Ok(entry) = store.ensure_repacked_otf("StartupSansSC-Regular", STARTUP_SANS_EMBEDDED)
    {
        sans_path = Some(entry.path);
    }

    let sans_face = sans_path
        .as_ref()
        .and_then(|path| load_mapped_skrifa_face(path, &mut mappings));
    let serif_face = serif_path
        .as_ref()
        .and_then(|path| load_mapped_skrifa_face(path, &mut mappings));

    let sans_measurer: Arc<dyn GlyphMeasurer + Send + Sync> = match sans_face {
        Some(face) => {
            registry.set_sans(face.clone());
            face
        }
        None => {
            sans_path = None;
            Arc::new(FallbackFont)
        }
    };

    let serif_measurer: Arc<dyn GlyphMeasurer + Send + Sync> = match serif_face {
        Some(face) => {
            registry.set_serif(face.clone());
            face
        }
        None => {
            serif_path = None;
            Arc::clone(&sans_measurer)
        }
    };

    let font_fingerprint = compute_font_fingerprint(sans_path.as_deref(), serif_path.as_deref());
    let warm_cache_path = data_dir.join("eink-glyph-cache.bin");
    let _ = registry.load_warm_cache(&warm_cache_path, font_fingerprint);

    LoadedFonts {
        registry,
        sans_measurer,
        serif_measurer,
        shared_store_root: store.root().to_path_buf(),
        sans_path,
        serif_path,
        font_fingerprint,
        _shared_mappings: mappings,
    }
}

fn compute_font_fingerprint(sans: Option<&Path>, serif: Option<&Path>) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for opt in [sans, serif] {
        match opt {
            Some(p) => {
                feed(p.to_string_lossy().as_bytes());
                let len = fs::metadata(p).map_or(0u64, |m| m.len());
                feed(&len.to_le_bytes());
            }
            None => feed(&[0u8]),
        }
    }
    h
}

/// Scan each candidate directory at most once (short-circuiting as soon as both
/// Sans and Serif are found in `/var/local/kindle-shared/fonts`).
fn find_sans_and_serif_single_pass(dirs: &[PathBuf]) -> (Option<PathBuf>, Option<PathBuf>) {
    const SANS_PATTERNS: &[&str] = &[
        "notosanssc-regular",
        "notosanscjksc-regular",
        "notosanssc",
        "stheiti",
        "sans",
    ];
    const SERIF_PATTERNS: &[&str] = &[
        "notoserifsc-regular",
        "notoserifcjksc-regular",
        "notoserifsc",
        "song",
        "caecilia",
        "serif",
    ];

    let mut sans_best: Option<(usize, PathBuf)> = None;
    let mut serif_best: Option<(usize, PathBuf)> = None;

    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut fonts: Vec<(String, PathBuf)> = entries
            .flatten()
            .map(|e| e.path())
            .filter_map(|path| {
                let ext = path.extension()?.to_str()?;
                if !ext.eq_ignore_ascii_case("otf") && !ext.eq_ignore_ascii_case("ttf") {
                    return None;
                }
                let lower = path.file_name()?.to_str()?.to_ascii_lowercase();
                if lower.starts_with("startupsans") {
                    return None;
                }
                Some((lower, path))
            })
            .collect();
        fonts.sort_by(|a, b| a.1.cmp(&b.1));

        for (lower, path) in &fonts {
            if sans_best.as_ref().is_none_or(|(rank, _)| *rank > 0) {
                if let Some(rank) = SANS_PATTERNS.iter().position(|p| lower.contains(p)) {
                    if sans_best.as_ref().is_none_or(|(best, _)| rank < *best) {
                        sans_best = Some((rank, path.clone()));
                    }
                }
            }
            if serif_best.as_ref().is_none_or(|(rank, _)| *rank > 0) {
                if let Some(rank) = SERIF_PATTERNS.iter().position(|p| lower.contains(p)) {
                    if serif_best.as_ref().is_none_or(|(best, _)| rank < *best) {
                        serif_best = Some((rank, path.clone()));
                    }
                }
            }
        }
        // Stop scanning later directories once the primary shared store has both faces.
        if sans_best.is_some() && serif_best.is_some() {
            break;
        }
    }

    (sans_best.map(|(_, p)| p), serif_best.map(|(_, p)| p))
}

fn select_shared_store(data_dir: &Path) -> SharedAssetStore {
    let default_root = Path::new(DEFAULT_SHARED_ROOT);
    let primary = SharedAssetStore::new(default_root);
    if fs::create_dir_all(default_root.join(FONTS_SUBDIR)).is_ok() {
        return primary;
    }
    let fallback_root = data_dir.join("shared-fonts");
    let _ = fs::create_dir_all(fallback_root.join(FONTS_SUBDIR));
    SharedAssetStore::with_min_free_bytes(fallback_root, 0)
}

fn candidate_font_dirs(shared_root: &Path, data_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![
        shared_root.join(FONTS_SUBDIR),
        data_dir.join("shared-fonts").join(FONTS_SUBDIR),
        data_dir.join("fonts"),
    ];
    #[cfg(target_os = "linux")]
    {
        dirs.push(PathBuf::from("/mnt/us/fonts"));
        dirs.push(PathBuf::from("/usr/java/lib/fonts"));
    }
    dirs
}

fn promote_to_shared_store(store: &SharedAssetStore, source: &Path) -> Option<PathBuf> {
    let stem = source.file_stem()?.to_str()?;
    let bytes = fs::read(source).ok()?;
    let entry = store.ensure_repacked_otf(stem, &bytes).ok()?;
    Some(entry.path)
}

fn load_mapped_skrifa_face(
    path: &Path,
    mappings: &mut Vec<MmapSharedAsset>,
) -> Option<Arc<SkrifaFace>> {
    // Open with `MAP_SHARED` + `MADV_RANDOM` via `kindle_fonts::MmapSharedAsset`
    // to suppress sequential readahead on large CJK OpenType fonts.
    if let Ok(mapped) = MmapSharedAsset::open(path, true) {
        mappings.push(mapped);
    }
    SkrifaFace::from_file(path, 0).ok().map(Arc::new)
}

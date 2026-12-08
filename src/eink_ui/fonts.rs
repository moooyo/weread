//! Shared-store font discovery delegating single-`mmap` loading, fingerprinting,
//! and warm glyph caching to `kindle_eink_ui::SharedFontBundle`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kindle_eink_ui::{FontFamily, FontRegistry, SharedFontBundle};
use kindle_fonts::{DEFAULT_SHARED_ROOT, FONTS_SUBDIR, SharedAssetStore};
use kindle_text_layout::GlyphMeasurer;

/// Embedded lightweight startup CJK subset unpacked by `build.rs` so the
/// native binary remains self-contained without embedding multi-megabyte full
/// Noto weights. Full Noto faces are shared via `/var/local/kindle-shared`.
#[cfg_attr(target_os = "linux", unsafe(link_section = ".rodata.startup_hot"))]
static STARTUP_SANS_EMBEDDED: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/fonts/StartupSansSC-Regular.otf"));

/// Loaded font handles backed by [`SharedFontBundle`] for both `FontRegistry`
/// rasterization and `kindle_text_layout` pagination measurement.
pub struct LoadedFonts {
    pub bundle: SharedFontBundle,
    pub registry: FontRegistry,
    pub sans_measurer: Arc<dyn GlyphMeasurer + Send + Sync>,
    pub serif_measurer: Arc<dyn GlyphMeasurer + Send + Sync>,
    pub shared_store_root: PathBuf,
    pub sans_path: Option<PathBuf>,
    pub serif_path: Option<PathBuf>,
    pub font_fingerprint: u64,
}

impl LoadedFonts {
    /// Create a zero-I/O fallback font set (ideal for fast unit tests).
    pub fn fallback_only(data_dir: &Path) -> Self {
        let bundle =
            SharedFontBundle::from_paths(data_dir, data_dir.join("shared-fonts"), None, None);
        Self::from_bundle(bundle)
    }

    fn from_bundle(bundle: SharedFontBundle) -> Self {
        let registry = bundle.build_registry(None);
        let sans_measurer: Arc<dyn GlyphMeasurer + Send + Sync> =
            Arc::new(bundle.measurer.for_family(FontFamily::Sans));
        let serif_measurer: Arc<dyn GlyphMeasurer + Send + Sync> =
            Arc::new(bundle.measurer.for_family(FontFamily::Serif));
        let shared_store_root = bundle.store_root.clone();
        let sans_path = bundle.sans_path.clone();
        let serif_path = bundle.serif_path.clone();
        let font_fingerprint = bundle.font_fingerprint;

        Self {
            bundle,
            registry,
            sans_measurer,
            serif_measurer,
            shared_store_root,
            sans_path,
            serif_path,
            font_fingerprint,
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

/// Resolve and load Sans/Serif OpenType faces via [`SharedFontBundle`] and
/// [`SharedAssetStore`] (`/var/local/kindle-shared`, falling back to
/// `<data_dir>/shared-fonts`), opening each face with a single `MAP_SHARED` +
/// `MADV_RANDOM` mapping.
pub fn load_shared_fonts(data_dir: &Path) -> LoadedFonts {
    let store = select_shared_store(data_dir);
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

    let bundle = SharedFontBundle::from_paths(
        data_dir,
        store.root().to_path_buf(),
        sans_path,
        serif_path,
    );
    LoadedFonts::from_bundle(bundle)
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
            if sans_best.as_ref().is_none_or(|(rank, _)| *rank > 0)
                && let Some(rank) = SANS_PATTERNS.iter().position(|p| lower.contains(p))
                && sans_best.as_ref().is_none_or(|(best, _)| rank < *best)
            {
                sans_best = Some((rank, path.clone()));
            }
            if serif_best.as_ref().is_none_or(|(rank, _)| *rank > 0)
                && let Some(rank) = SERIF_PATTERNS.iter().position(|p| lower.contains(p))
                && serif_best.as_ref().is_none_or(|(best, _)| rank < *best)
            {
                serif_best = Some((rank, path.clone()));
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

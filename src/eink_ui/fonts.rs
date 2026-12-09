//! Shared-store font discovery delegating single-`mmap` loading, fingerprinting,
//! and warm glyph caching to `kindle_eink_ui::SharedFontBundle`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use kindle_eink_ui::{FontFamily, FontRegistry, SharedFontBundle};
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
/// `/var/local/kindle-shared` (falling back to `<data_dir>/shared-fonts` with
/// the embedded startup CJK subset when full Noto fonts are absent).
pub fn load_shared_fonts(data_dir: &Path) -> LoadedFonts {
    let bundle = SharedFontBundle::load_from_shared_store_with_startup_fallback(
        data_dir,
        "NotoSansSC-Regular",
        "NotoSerifSC-Regular",
        Some(STARTUP_SANS_EMBEDDED),
    );
    LoadedFonts::from_bundle(bundle)
}

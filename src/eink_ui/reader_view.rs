//! Unified `kindle-reader-kit` + `kindle-book-kit` E-ink reader state and view:
//! - True zero-copy `Arc<LaidOutPage>` inside `PageScene::Composite` (zero
//!   `(*page).clone()` and single-pass pagination).
//! - Shared `kindle_reader_kit::ReaderController` with `ControlProfile::Text`,
//!   `ReaderAppConfig` (4 tabs: TOC / Display / Text / Thoughts + top-bar
//!   in-book search), `ReaderDrawerState`, unified `ImageLightboxState`,
//!   session duration timer, and layout-bound Scribe EMR ink keys.
//! - Reusable `render_reader_left_drawer` for WeRead chapter thoughts/highlights,
//!   immersive tap-on-dashed-underline thought modal, and `kindle_book_kit`
//!   in-book search overlay.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use chrono::Utc;
use kindle_book_kit::{
    AnnotationPageKey, BookReaderController, ChapterPrelayoutWorker, FlushReason, FontChoice,
    InBookSearchHit, InkAnnotationStore, InkLayoutSignature, PageTurnOutcome, PrelayoutKey,
    ProgressFlushPolicy, ReaderMargins, ReaderTypographyPrefs,
};
use kindle_eink_ui::{
    Align, BoxStyle, Edges, FontFamily, Gray, GrayImageRef, IconId, ImageFit, InlineImageSlot,
    Justify, LayoutStyle, PressStyle, RectI32, RichTextSpan, Size, StylusStroke, TextAlign,
    TextInputState, TextSpanStyle, TextStyle, ThemeMetrics, Ui, action_button, bar_button,
    empty_state, modal_backdrop, modal_dialog, pager, status_bar, tab_strip_styled, text_input,
    touch_keyboard,
};
use kindle_hw::profile::DeviceProfile;
use kindle_hw::refresh::SwipeDirection;
use kindle_hw::status::SystemStatusSnapshot;
use kindle_ime::{Dictionary, ImeController};
use kindle_reader_kit::{
    ArcGlyphMeasurer, ControlProfile, PageScene, PanelActionButton, PanelRow, ReaderAction,
    ReaderAppConfig, ReaderAppTab, ReaderController, ReaderDrawerState, ReaderDrawerTab,
    ReaderFontEntry, ReaderPanelTab, ReaderRenderExtras, TextControlState, TextPrelayoutCache,
    TocItem, build_layout_bound_annotation_key, build_text_page_scene, compute_page_anchor_hash,
    is_toc_tab_active, reader_drawer_rows_per_page, render_reader_left_drawer, render_reader_view,
    render_reader_view_mapped, save_ink_if_dirty,
};
use kindle_text_layout::{
    BlockBoxSpec, GlyphMeasurer, LaidOutPage, LayoutConfig, PlacedBlockBox, RichBlock, SpanStyle,
    paginate, paginate_with_blocks,
};

use crate::article::ArticleDocument;
use crate::domain::{Annotation, Bookmark, Chapter};
use crate::i18n;

use super::{Action, ImeTarget};

/// Active overlay sub-panel inside the reader screen.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReaderSubPanel {
    #[default]
    None,
    Toc,
    Typography,
    Frontlight,
    RefreshPolicy,
    Notes,
    Thoughts,
}

impl ReaderSubPanel {
    pub const fn to_reader_panel_tab(self) -> ReaderPanelTab {
        match self {
            Self::None | Self::Toc | Self::Notes => ReaderPanelTab::None,
            Self::Frontlight | Self::RefreshPolicy => ReaderPanelTab::Display,
            Self::Typography => ReaderPanelTab::ModeSettings,
            Self::Thoughts => ReaderPanelTab::App(0),
        }
    }

    pub const fn from_reader_panel_tab(tab: ReaderPanelTab) -> Self {
        match tab {
            ReaderPanelTab::None => Self::None,
            ReaderPanelTab::Display => Self::Frontlight,
            ReaderPanelTab::ModeSettings => Self::Typography,
            ReaderPanelTab::App(_) => Self::Thoughts,
        }
    }
}

/// Filter inside WeRead's chapter thoughts & highlights left drawer.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ThoughtsFilter {
    #[default]
    All,
    Thoughts,
    Highlights,
}

/// Thought detail modal opened by tapping a dashed-underline sentence in immersive reading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveThoughtModal {
    pub quote: String,
    pub note: String,
    pub chapter_index: u32,
    pub char_offset: u32,
}

/// Inline illustration anchor discovered during single-pass HTML extraction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineImageAnchor {
    pub image_id: String,
    pub url: String,
    pub caption: String,
    pub byte_offset: usize,
    pub width_px: u32,
    pub height_px: u32,
}

/// Result of single-pass HTML/plain chapter content preparation (callable on a
/// background worker thread for HTML pre-layout as well as inline).
#[derive(Clone, Debug)]
pub struct ParsedChapterContent {
    pub source: Arc<str>,
    pub rich_blocks: Vec<RichBlock>,
    pub base_spans: Vec<RichTextSpan>,
    pub image_anchors: Vec<InlineImageAnchor>,
}

/// Pure HTML + plain-text flattening into a single `Arc<str>` with byte-range
/// `RichTextSpan`s and `InlineImageAnchor`s. Safe to execute off the UI thread
/// so HTML chapters can be fed into `ChapterPrelayoutWorker`.
pub fn parse_chapter_content_with_colors(
    html: Option<&str>,
    plain_text: &str,
    secondary: Gray,
    pale: Gray,
    muted: Gray,
) -> ParsedChapterContent {
    let mut rich_blocks = Vec::new();
    let mut flattened = String::new();
    let mut base_spans = Vec::new();
    let mut image_anchors = Vec::new();

    if let Some(raw_html) = html
        && !raw_html.trim().is_empty()
        && let Ok(doc) = ArticleDocument::parse_checked(raw_html, plain_text)
        && !doc.is_empty()
    {
        let doc_images: HashMap<String, (String, String)> = doc
            .images()
            .into_iter()
            .map(|img| (img.id, (img.url, img.caption)))
            .collect();
        rich_blocks = doc.to_rich_blocks();
        for block in &rich_blocks {
            match block {
                RichBlock::Heading { text, .. } => {
                    if !flattened.is_empty() {
                        flattened.push('\n');
                    }
                    let start = flattened.len();
                    flattened.push_str(text);
                    let end = flattened.len();
                    base_spans.push(RichTextSpan::new(
                        start,
                        end,
                        TextSpanStyle {
                            bold: true,
                            ..TextSpanStyle::default()
                        },
                    ));
                }
                RichBlock::Paragraph {
                    text,
                    spans: block_spans,
                    quote_bar,
                    ..
                } => {
                    if !flattened.is_empty() {
                        flattened.push('\n');
                    }
                    let base = flattened.len();
                    flattened.push_str(text);
                    let end = flattened.len();
                    if *quote_bar {
                        base_spans.push(RichTextSpan::new(
                            base,
                            end,
                            TextSpanStyle {
                                dashed_underline: true,
                                fg_override: Some(secondary),
                                ..TextSpanStyle::default()
                            },
                        ));
                    }
                    for st in block_spans {
                        let s = base.saturating_add(st.start).min(end);
                        let e = base.saturating_add(st.end).min(end);
                        if s < e {
                            let style = match st.style {
                                SpanStyle::Bold | SpanStyle::Heading(_) => TextSpanStyle {
                                    bold: true,
                                    ..TextSpanStyle::default()
                                },
                                SpanStyle::Highlight => TextSpanStyle {
                                    highlight_bg: Some(pale),
                                    underline: true,
                                    ..TextSpanStyle::default()
                                },
                                SpanStyle::Quote | SpanStyle::Italic => TextSpanStyle {
                                    fg_override: Some(secondary),
                                    ..TextSpanStyle::default()
                                },
                                _ => TextSpanStyle::default(),
                            };
                            base_spans.push(RichTextSpan::new(s, e, style));
                        }
                    }
                }
                RichBlock::Image {
                    image_id,
                    width_px,
                    height_px,
                    caption,
                } => {
                    if !flattened.is_empty() {
                        flattened.push('\n');
                    }
                    let byte_offset = flattened.len();
                    let (url, doc_cap) = doc_images
                        .get(image_id)
                        .cloned()
                        .unwrap_or_default();
                    let resolved_caption = caption
                        .as_deref()
                        .filter(|c| !c.trim().is_empty())
                        .map(str::to_owned)
                        .unwrap_or(doc_cap);
                    image_anchors.push(InlineImageAnchor {
                        image_id: image_id.clone(),
                        url,
                        caption: resolved_caption.clone(),
                        byte_offset,
                        width_px: (*width_px).max(120),
                        height_px: (*height_px).max(90),
                    });
                    if !resolved_caption.is_empty() {
                        let start = flattened.len();
                        flattened.push_str(&resolved_caption);
                        let end = flattened.len();
                        base_spans.push(RichTextSpan::new(
                            start,
                            end,
                            TextSpanStyle {
                                fg_override: Some(muted),
                                ..TextSpanStyle::default()
                            },
                        ));
                    }
                }
                RichBlock::Divider => {
                    if !flattened.is_empty() {
                        flattened.push('\n');
                    }
                    flattened.push_str("────────");
                }
            }
        }
    }

    if flattened.trim().is_empty() {
        flattened = if plain_text.trim().is_empty() {
            i18n::text("no_content")
        } else {
            plain_text.to_owned()
        };
    }

    ParsedChapterContent {
        source: Arc::from(flattened),
        rich_blocks,
        base_spans,
        image_anchors,
    }
}

/// Resolved inline image slot anchored onto a specific paginated `LaidOutPage`.
#[derive(Clone, Debug)]
pub struct ResolvedInlineImage {
    pub page_index: usize,
    pub image_id: String,
    pub caption: String,
    pub rect: RectI32,
    pub image: GrayImageRef,
}

/// Build the declarative `ReaderAppConfig` for WeRead (Decision D2=C):
/// 4 bottom tabs (`TOC`, `Display`, `Text`, `Thoughts`), top-bar in-book search
/// enabled, simplified/traditional conversion disabled.
pub fn build_weread_reader_app_config(
    thoughts_count: usize,
    highlights_count: usize,
    show_popular: bool,
    show_mine: bool,
    can_sync: bool,
) -> ReaderAppConfig {
    let summary = i18n::format(
        "weread_thoughts_count_fmt",
        &[
            ("thoughts", thoughts_count.to_string()),
            ("highlights", highlights_count.to_string()),
        ],
    );
    let has_chapter_items = thoughts_count + highlights_count > 0;
    let thoughts_tab = ReaderAppTab {
        id: "thoughts".to_owned(),
        icon: IconId::List,
        label: i18n::text("weread_thoughts_tab"),
        rows: vec![
            PanelRow::Value {
                label: i18n::text("weread_thoughts_chapter"),
                value: summary,
                button: Some(
                    PanelActionButton::new(i18n::text("weread_thoughts_sync"), "sync_chapter")
                        .with_enabled(can_sync),
                ),
            },
            PanelRow::Switch {
                label: i18n::text("weread_thoughts_display"),
                text: i18n::text("weread_thoughts_popular"),
                on: show_popular,
                enabled: true,
                action_id: "toggle_popular".to_owned(),
            },
            PanelRow::Switch {
                label: i18n::text("weread_thoughts_mine_label"),
                text: i18n::text("weread_thoughts_mine_switch"),
                on: show_mine,
                enabled: true,
                action_id: "toggle_mine".to_owned(),
            },
            PanelRow::Actions {
                label: i18n::text("weread_thoughts_view"),
                buttons: vec![
                    PanelActionButton::new(
                        i18n::text("weread_thoughts_chapter_all"),
                        "open_chapter_thoughts",
                    )
                    .with_enabled(has_chapter_items),
                    PanelActionButton::new(
                        i18n::text("weread_thoughts_book_notes"),
                        "open_book_notes",
                    ),
                ],
            },
        ],
    };

    ReaderAppConfig {
        search: true,
        script: false,
        tabs: vec![thoughts_tab],
    }
}

/// Height of the single bottom tab bar rendered by `kindle_reader_kit`.
pub const fn unified_bottom_bar_height(t: &ThemeMetrics) -> u16 {
    t.bottom_nav_height
}

/// Paginated state for the active book and chapter in the native reader,
/// unifying `kindle_reader_kit::ReaderController` with `kindle_book_kit`.
pub struct ReaderState {
    pub book_id: String,
    pub book_title: String,
    pub book_author: String,
    pub chapters: Vec<Chapter>,
    pub chapter_index: u32,
    pub chapter_title: String,
    pub source: Arc<str>,
    pub rich_blocks: Vec<RichBlock>,
    pub base_spans: Vec<RichTextSpan>,
    pub rich_spans: Arc<[RichTextSpan]>,
    pub image_anchors: Vec<InlineImageAnchor>,
    pub decoded_inline_images: HashMap<String, GrayImageRef>,
    pub inline_images: Vec<ResolvedInlineImage>,
    placed_block_boxes: Vec<(usize, PlacedBlockBox)>,
    last_measurer: Option<Arc<dyn GlyphMeasurer + Send + Sync>>,

    pub unified: ReaderController,
    pub controller: BookReaderController,
    pub typography: ReaderTypographyPrefs,
    pub prelayout: TextPrelayoutCache,
    pub preparsed_neighbors: HashMap<u32, ParsedChapterContent>,
    pub ink_store: InkAnnotationStore,
    pub ink_path: PathBuf,
    ink_loaded: bool,
    pub active_stylus_stroke: Option<StylusStroke>,
    pub layout_config: LayoutConfig,

    pub chrome_visible: bool,
    pub sub_panel: ReaderSubPanel,
    pub toc_page: usize,
    pub notes_page: usize,
    pub bookmarks: Vec<Bookmark>,
    pub annotations: Vec<Annotation>,

    // WeRead Thoughts App Tab & drawer/modal state (Decision D2=C).
    pub show_popular_thoughts: bool,
    pub show_my_highlights: bool,
    pub can_sync_thoughts: bool,
    pub thoughts_filter: ThoughtsFilter,
    pub active_thought_modal: Option<ActiveThoughtModal>,

    // In-book search overlay state (Decision D3=A).
    pub in_book_search_open: bool,
    pub in_book_search_input: TextInputState,
    pub in_book_search_hits: Vec<InBookSearchHit>,
    pub in_book_search_page: usize,

    // Real active reading session tracking.
    pub session_id: String,
    pub session_started_utc: Option<i64>,
    pub last_reported_elapsed_secs: u64,

    // Typography controls mirrored into `typography` and `unified.panel.profile`.
    pub font_family: FontFamily,
    pub font_size_px: u16,
    /// Line height in tenths (`12..=24` -> `1.2..=2.4`).
    pub line_height_tenths: u16,
    /// Horizontal reading margin in logical pixels (`16..=72`).
    pub horiz_margin_px: u16,
    /// Whether print-grade CJK/Latin typography is enabled.
    pub print_typography: bool,
    pub last_viewport: (u32, u32),
}

impl ReaderState {
    pub fn empty(profile: DeviceProfile, data_dir: &Path) -> Self {
        let scribe = profile.is_scribe();
        let margins = ReaderMargins::for_profile(profile);
        let mut typography = ReaderTypographyPrefs::for_profile(profile);
        let font_size_px = if scribe { 24 } else { 20 };
        let horiz_margin_px = margins.left;
        typography.set_font_size(f32::from(font_size_px));
        typography.set_line_height(1.6);
        typography.margins = margins;
        typography.set_print_grade(true);

        let mut text_ctrl = TextControlState::for_profile(profile);
        text_ctrl.set_font_size(f32::from(font_size_px));
        text_ctrl.set_line_height(1.6);
        text_ctrl.margins = margins;
        text_ctrl.cjk_squeeze = true;

        // Defer `build_weread_reader_app_config` and i18n placeholder strings
        // until `open_reader()` / in-book search so Library Frame #1 avoids
        // reader-specific allocations on cold start.
        let unified = ReaderController::new(
            "",
            "",
            ControlProfile::Text(text_ctrl),
            Instant::now(),
        );

        let ink_path = data_dir.join("ink-annotations.kink");
        let ink_store = InkAnnotationStore::default();

        Self {
            book_id: String::new(),
            book_title: String::new(),
            book_author: String::new(),
            chapters: Vec::new(),
            chapter_index: 0,
            chapter_title: String::new(),
            source: Arc::from(""),
            rich_blocks: Vec::new(),
            base_spans: Vec::new(),
            rich_spans: Arc::from([]),
            image_anchors: Vec::new(),
            decoded_inline_images: HashMap::new(),
            inline_images: Vec::new(),
            placed_block_boxes: Vec::new(),
            last_measurer: None,
            unified,
            controller: BookReaderController::new("", 0, ProgressFlushPolicy::default()),
            typography,
            prelayout: TextPrelayoutCache::new(3),
            preparsed_neighbors: HashMap::new(),
            ink_store,
            ink_path,
            ink_loaded: false,
            active_stylus_stroke: None,
            layout_config: LayoutConfig::default(),
            chrome_visible: false,
            sub_panel: ReaderSubPanel::None,
            toc_page: 0,
            notes_page: 0,
            bookmarks: Vec::new(),
            annotations: Vec::new(),
            show_popular_thoughts: true,
            show_my_highlights: true,
            can_sync_thoughts: false,
            thoughts_filter: ThoughtsFilter::All,
            active_thought_modal: None,
            in_book_search_open: false,
            in_book_search_input: TextInputState::new(""),
            in_book_search_hits: Vec::new(),
            in_book_search_page: 0,
            session_id: String::new(),
            session_started_utc: None,
            last_reported_elapsed_secs: 0,
            font_family: FontFamily::Serif,
            font_size_px,
            line_height_tenths: 16,
            horiz_margin_px,
            print_typography: true,
            last_viewport: (0, 0),
        }
    }

    pub fn vertical_margin_px(theme: &ThemeMetrics) -> u16 {
        ReaderMargins::for_profile(theme.profile).top
    }

    /// Count `(thoughts, highlights)` for the active chapter.
    pub fn current_chapter_thought_counts(&self) -> (usize, usize) {
        let mut thoughts = 0usize;
        let mut highlights = 0usize;
        for ann in &self.annotations {
            if ann.chapter_index != self.chapter_index {
                continue;
            }
            if ann.note.trim().is_empty() {
                highlights += 1;
            } else {
                thoughts += 1;
            }
        }
        (thoughts, highlights)
    }

    /// Filtered annotations for the active chapter shown in the thoughts drawer.
    pub fn filtered_chapter_annotations(&self) -> Vec<&Annotation> {
        self.annotations
            .iter()
            .filter(|ann| ann.chapter_index == self.chapter_index)
            .filter(|ann| match self.thoughts_filter {
                ThoughtsFilter::All => true,
                ThoughtsFilter::Thoughts => !ann.note.trim().is_empty(),
                ThoughtsFilter::Highlights => ann.note.trim().is_empty(),
            })
            .collect()
    }

    /// Refresh the declarative `ReaderAppConfig` (Thoughts App Tab rows/counts).
    pub fn refresh_app_config(&mut self) {
        let (thoughts, highlights) = self.current_chapter_thought_counts();
        self.unified.panel.app_config = build_weread_reader_app_config(
            thoughts,
            highlights,
            self.show_popular_thoughts,
            self.show_my_highlights,
            self.can_sync_thoughts,
        );
    }

    /// Synchronize flat typography fields into both [`ReaderTypographyPrefs`]
    /// and `unified.panel.profile` (`ControlProfile::Text`), then compute the
    /// [`LayoutConfig`] for `theme`.
    pub fn build_layout_config(&mut self, theme: &ThemeMetrics) -> LayoutConfig {
        let v_margin = Self::vertical_margin_px(theme);
        let h_margin = self.horiz_margin_px.clamp(12, 96);
        let margins = if h_margin == ReaderMargins::COMPACT.left {
            ReaderMargins::COMPACT
        } else if h_margin == ReaderMargins::STANDARD.left {
            ReaderMargins::STANDARD
        } else if h_margin == ReaderMargins::WIDE.left {
            ReaderMargins::WIDE
        } else {
            ReaderMargins {
                top: v_margin,
                right: h_margin,
                bottom: v_margin,
                left: h_margin,
            }
        };

        let existing_choice = match &self.unified.panel.profile {
            ControlProfile::Text(txt) => txt.font_choice.clone(),
            ControlProfile::Comic(_) => FontChoice::Songti,
        };
        let font_choice = match &existing_choice {
            FontChoice::Custom(_) => existing_choice,
            _ => match self.font_family {
                FontFamily::Serif => match existing_choice {
                    FontChoice::Kaiti => FontChoice::Kaiti,
                    _ => FontChoice::Songti,
                },
                FontFamily::Sans => match existing_choice {
                    FontChoice::SystemSans => FontChoice::SystemSans,
                    _ => FontChoice::Heiti,
                },
            },
        };
        let font_size = f32::from(self.font_size_px.clamp(14, 48));
        let line_height = f32::from(self.line_height_tenths.clamp(12, 24)) / 10.0;

        self.typography.font_choice = font_choice.clone();
        self.typography.set_font_size(font_size);
        self.typography.set_line_height(line_height);
        self.typography.paragraph_spacing_px = f32::from(self.font_size_px) * 0.45;
        self.typography.first_line_indent_em = 2.0;
        self.typography.margins = margins;
        self.typography.set_print_grade(self.print_typography);
        self.typography.dark_mode = theme.dark_surface;

        if let ControlProfile::Text(txt) = &mut self.unified.panel.profile {
            txt.font_choice = font_choice;
            txt.set_font_size(font_size);
            txt.set_line_height(line_height);
            txt.margins = margins;
            txt.cjk_squeeze = self.print_typography;
            if !theme.profile.is_scribe() {
                txt.emr_ink_enabled = false;
            }
            self.typography.justify =
                txt.alignment == kindle_reader_kit::TextAlignment::Justify;
        }
        self.unified.panel.display.dark_mode = theme.dark_surface;

        self.typography
            .to_layout_config(theme.logical_width as f32, theme.logical_height as f32, None)
    }

    /// Lazily load persisted Scribe EMR ink strokes on first reader entry.
    pub fn ensure_ink_loaded(&mut self) {
        if self.ink_loaded {
            return;
        }
        self.ink_loaded = true;
        if let Ok(loaded) = InkAnnotationStore::load_or_empty(&self.ink_path) {
            self.ink_store = loaded;
        }
    }

    #[inline]
    fn current_page_anchor_hash(&self) -> u64 {
        let Some(page) = self.current_page() else {
            return 0;
        };
        compute_page_anchor_hash(&self.source, &page)
    }

    fn sync_unified_page_turn(&mut self) {
        self.unified
            .set_position_anchors(self.current_byte_offset(), self.current_page_anchor_hash());
        self.unified.set_chrome_visible(self.chrome_visible);
    }

    /// Sync chapter/page/chrome/drawer metadata into the unified `ReaderController`.
    pub fn sync_unified_controller(&mut self) {
        self.unified.set_chapter_info(
            self.chapter_index as usize,
            self.chapters.len().max(1),
            self.chapter_title.clone(),
            self.page_index(),
            self.page_count(),
        );
        self.unified.set_position_anchors(
            self.current_byte_offset(),
            self.current_page_anchor_hash(),
        );
        self.unified.set_chrome_visible(self.chrome_visible);
        if self.chrome_visible {
            match self.sub_panel {
                ReaderSubPanel::Toc => {
                    self.unified.panel.active_tab = ReaderPanelTab::None;
                    if !matches!(
                        self.unified.panel.drawer,
                        ReaderDrawerState::Open(ReaderDrawerTab::Toc | ReaderDrawerTab::Bookmarks)
                    ) {
                        self.unified.panel.drawer = ReaderDrawerState::Open(ReaderDrawerTab::Toc);
                    }
                }
                ReaderSubPanel::Notes => {
                    self.unified.panel.active_tab = ReaderPanelTab::None;
                    self.unified.panel.drawer = ReaderDrawerState::Open(ReaderDrawerTab::Custom);
                }
                other => {
                    self.unified.panel.drawer = ReaderDrawerState::Closed;
                    self.unified.panel.active_tab = other.to_reader_panel_tab();
                }
            }
        } else {
            self.unified.panel.drawer = ReaderDrawerState::Closed;
            self.unified.panel.active_tab = ReaderPanelTab::None;
        }
        self.unified.panel.toc_page = self.toc_page;
        self.refresh_app_config();
    }

    /// Deterministic layout fingerprint covering typography settings + viewport.
    pub fn layout_fingerprint(&self, theme: &ThemeMetrics) -> u64 {
        self.typography
            .layout_fingerprint(theme.logical_width, theme.logical_height)
    }

    /// Ensure the background [`ChapterPrelayoutWorker`] is running for `self.font_family`.
    pub fn ensure_prelayout_worker(
        &mut self,
        measurer: Arc<dyn GlyphMeasurer + Send + Sync>,
    ) -> &ChapterPrelayoutWorker {
        self.last_measurer = Some(Arc::clone(&measurer));
        self.prelayout.ensure_worker(self.font_family, measurer)
    }

    /// Drop any pre-laid-out chapters (e.g. after typography changes).
    pub fn clear_prelayout_cache(&self) {
        self.prelayout.clear();
    }

    /// Reset controller and start a fresh reading session timer for a book.
    pub fn reset_for_book(&mut self, book_id: &str, book_title: &str, chapter_count: usize) {
        self.reset_for_book_at(book_id, book_title, chapter_count, Instant::now());
    }

    /// Reset controller with an explicit [`Instant`] (deterministic for unit tests).
    pub fn reset_for_book_at(
        &mut self,
        book_id: &str,
        book_title: &str,
        chapter_count: usize,
        now: Instant,
    ) {
        let policy = self.controller.flush_policy();
        let tap_zone = self.unified.tap_zone_preset();
        self.controller = BookReaderController::new(book_id, chapter_count, policy);
        self.controller.set_tap_zone_preset(tap_zone);
        let profile = self.unified.panel.profile.clone();
        let display = self.unified.panel.display;
        let mut unified = ReaderController::new(book_id, book_title, profile, now);
        unified.panel.display = display;
        unified.set_flush_policy(policy);
        unified.set_tap_zone_preset(tap_zone);
        self.unified = unified;
        self.refresh_app_config();
        let started_utc = Utc::now().timestamp();
        self.session_started_utc = Some(started_utc);
        self.session_id = format!("rs-{book_id}-{started_utc}");
        self.last_reported_elapsed_secs = 0;
        self.active_thought_modal = None;
        self.in_book_search_open = false;
        self.in_book_search_hits.clear();
        self.in_book_search_page = 0;
        self.preparsed_neighbors.clear();
        self.decoded_inline_images.clear();
        self.inline_images.clear();
        self.image_anchors.clear();
        self.placed_block_boxes.clear();
        self.clear_prelayout_cache();
    }

    pub fn active_reading_elapsed_secs(&self, now: Instant) -> u64 {
        self.unified.elapsed_secs(now)
    }

    pub fn take_reading_elapsed_delta(&mut self, now: Instant) -> (u64, u32) {
        let total = self.unified.elapsed_secs(now);
        let delta = total.saturating_sub(self.last_reported_elapsed_secs);
        self.last_reported_elapsed_secs = total;
        (total, delta.min(u32::MAX as u64) as u32)
    }

    pub fn pause_reading_session(&mut self, now: Instant) {
        self.unified.pause_session(now);
    }

    pub fn resume_reading_session(&mut self, now: Instant) {
        self.unified.resume_session(now);
    }

    pub fn apply_parsed_chapter_content(
        &mut self,
        parsed: ParsedChapterContent,
        theme: &ThemeMetrics,
    ) {
        self.source = parsed.source;
        self.rich_blocks = parsed.rich_blocks;
        self.base_spans = parsed.base_spans.clone();
        self.image_anchors = parsed.image_anchors;
        self.decoded_inline_images.clear();
        self.inline_images.clear();
        self.placed_block_boxes.clear();
        self.rebuild_rich_spans(parsed.base_spans, theme);
    }

    pub fn set_chapter_content(
        &mut self,
        html: Option<&str>,
        plain_text: &str,
        theme: &ThemeMetrics,
    ) {
        let parsed = parse_chapter_content_with_colors(
            html,
            plain_text,
            theme.palette.secondary,
            theme.palette.pale,
            theme.palette.muted,
        );
        self.apply_parsed_chapter_content(parsed, theme);
    }

    /// Rebuild `rich_spans` overlaying chapter annotations honoring both
    /// `show_popular_thoughts` and `show_my_highlights` switches.
    pub fn refresh_annotation_spans(&mut self, theme: &ThemeMetrics) {
        let base = self.base_spans.clone();
        self.rebuild_rich_spans(base, theme);
        self.refresh_app_config();
    }

    fn rebuild_rich_spans(&mut self, mut spans: Vec<RichTextSpan>, theme: &ThemeMetrics) {
        for ann in &self.annotations {
            if ann.chapter_index != self.chapter_index || ann.end <= ann.start {
                continue;
            }
            let has_thought = !ann.note.trim().is_empty();
            if has_thought && !self.show_popular_thoughts {
                continue;
            }
            if !has_thought && !self.show_my_highlights {
                continue;
            }
            let b_start = self.byte_offset_for_char(ann.start);
            let b_end = self.byte_offset_for_char(ann.end);
            if b_start < b_end {
                spans.push(RichTextSpan::new(
                    b_start,
                    b_end,
                    TextSpanStyle {
                        underline: !has_thought,
                        dashed_underline: has_thought,
                        highlight_bg: (!has_thought).then_some(theme.palette.pale),
                        ..TextSpanStyle::default()
                    },
                ));
            }
        }
        spans.sort_by_key(|s| (s.byte_start, s.byte_end));
        self.rich_spans = Arc::from(spans);
    }

    /// Find the first chapter thought/annotation covering `byte_range` (used when
    /// tapping a dashed-underline span in immersive reading).
    pub fn find_annotation_for_byte_range(&self, b_start: usize, b_end: usize) -> Option<&Annotation> {
        self.annotations
            .iter()
            .filter(|ann| ann.chapter_index == self.chapter_index && ann.end > ann.start)
            .find(|ann| {
                let s = self.byte_offset_for_char(ann.start);
                let e = self.byte_offset_for_char(ann.end);
                s < b_end && b_start < e
            })
    }

    pub fn install_prelayout_chapter(
        &mut self,
        chapter_index: u32,
        pages: Vec<Arc<LaidOutPage>>,
        total_bytes: usize,
        config: LayoutConfig,
        target_byte_offset: Option<usize>,
        start_at_end: bool,
        theme: &ThemeMetrics,
    ) -> Option<FlushReason> {
        self.record_placed_block_boxes_from_arcs(&pages);
        self.layout_config = config;
        self.last_viewport = (theme.logical_width, theme.logical_height);
        self.controller.set_chapter_count(self.chapters.len().max(1));
        let flush = self.controller.set_chapter_arc_pages(
            chapter_index as usize,
            pages,
            total_bytes,
            target_byte_offset,
            start_at_end,
            Instant::now(),
        );
        self.recompute_inline_image_slots();
        self.sync_unified_controller();
        flush
    }

    fn build_block_box_specs(&self, config: &LayoutConfig) -> Vec<BlockBoxSpec> {
        if self.image_anchors.is_empty() {
            return Vec::new();
        }
        let content_w = config.width.max(1.0);
        let page_h = config.height.max(1.0);
        let max_img_h = (page_h * 0.48).max(160.0).min(page_h);
        let placeholder_w = (content_w * 0.78).max(1.0);
        let placeholder_h = (page_h * 0.32).clamp(120.0, 320.0).min(page_h);

        self.image_anchors
            .iter()
            .enumerate()
            .map(|(idx, anchor)| {
                let (width, height) =
                    if let Some(img) = self.decoded_inline_images.get(&anchor.image_id) {
                        let raw_w = (img.width.max(1)) as f32;
                        let raw_h = (img.height.max(1)) as f32;
                        let scale = (content_w / raw_w).min(max_img_h / raw_h).min(1.0);
                        ((raw_w * scale).max(1.0), (raw_h * scale).max(1.0))
                    } else {
                        (placeholder_w, placeholder_h)
                    };
                BlockBoxSpec {
                    byte_offset: anchor.byte_offset,
                    width,
                    height,
                    tag: idx as u32,
                }
            })
            .collect()
    }

    pub fn repaginate(
        &mut self,
        theme: &ThemeMetrics,
        measurer: Arc<dyn GlyphMeasurer + Send + Sync>,
        target_byte_offset: Option<usize>,
    ) -> Option<FlushReason> {
        let prev_byte = target_byte_offset.unwrap_or_else(|| self.current_byte_offset());
        let config = self.build_layout_config(theme);

        if self.source.trim().is_empty() {
            self.source = Arc::from(i18n::text("no_content"));
        }

        self.layout_config = config;
        self.last_viewport = (theme.logical_width, theme.logical_height);
        self.last_measurer = Some(Arc::clone(&measurer));

        let adapter = ArcGlyphMeasurer(measurer);
        let block_specs = self.build_block_box_specs(&config);
        let doc = if block_specs.is_empty() {
            paginate(&self.source, &config, &adapter)
        } else {
            paginate_with_blocks(&self.source, &config, &adapter, &block_specs)
        };
        let resolved_page = doc.page_for_byte_offset(prev_byte);
        self.record_placed_block_boxes_from_slice(&doc.pages);

        self.controller.set_chapter_count(self.chapters.len().max(1));
        let flush = self.controller.set_chapter_pages(
            self.chapter_index as usize,
            doc,
            Some(prev_byte),
            false,
            Instant::now(),
        );
        if self.controller.page_index() != resolved_page {
            let _ = self.controller.jump_to_page(resolved_page, Instant::now());
        }
        self.recompute_inline_image_slots();
        self.sync_unified_controller();
        flush
    }

    pub fn enqueue_neighbor_prelayout(
        &mut self,
        theme: &ThemeMetrics,
        measurer: Arc<dyn GlyphMeasurer + Send + Sync>,
        next_text: Option<Arc<str>>,
        prev_text: Option<Arc<str>>,
    ) {
        if next_text.is_none() && prev_text.is_none() {
            return;
        }
        let config = self.layout_config;
        let fp = self.layout_fingerprint(theme);
        let cur = self.chapter_index as usize;
        let worker = self.ensure_prelayout_worker(measurer);
        let _ = worker.enqueue_neighbors(cur, next_text, prev_text, config, fp);
    }

    pub fn enqueue_single_prelayout(
        &mut self,
        chapter_index: u32,
        text: Arc<str>,
        priority: kindle_book_kit::PrelayoutPriority,
        theme: &ThemeMetrics,
        measurer: Arc<dyn GlyphMeasurer + Send + Sync>,
    ) {
        let config = self.layout_config;
        let fp = self.layout_fingerprint(theme);
        let worker = self.ensure_prelayout_worker(measurer);
        worker.enqueue(kindle_book_kit::PrelayoutJob {
            key: PrelayoutKey {
                chapter_index: chapter_index as usize,
                layout_fingerprint: fp,
            },
            priority,
            text,
            config,
        });
    }

    pub fn take_prelaid_chapter(
        &self,
        chapter_index: u32,
        theme: &ThemeMetrics,
    ) -> Option<kindle_book_kit::PrelayoutChapter> {
        self.prelayout
            .take_ready(chapter_index as usize, self.layout_fingerprint(theme))
    }

    #[inline]
    pub fn page_index(&self) -> usize {
        self.controller.page_index()
    }

    #[inline]
    pub fn page_count(&self) -> usize {
        self.controller.page_count().max(1)
    }

    #[inline]
    pub fn current_page(&self) -> Option<Arc<LaidOutPage>> {
        self.controller.current_page()
    }

    pub fn current_byte_offset(&self) -> usize {
        self.controller.current_byte_offset()
    }

    pub fn current_char_offset(&self) -> u32 {
        let byte = self.current_byte_offset().min(self.source.len());
        let mut clamped = byte;
        while clamped > 0 && !self.source.is_char_boundary(clamped) {
            clamped -= 1;
        }
        self.source[..clamped].chars().count() as u32
    }

    pub fn byte_offset_for_char(&self, char_offset: u32) -> usize {
        self.source
            .char_indices()
            .nth(char_offset as usize)
            .map_or(self.source.len(), |(idx, _)| idx)
    }

    pub fn progress_ratio(&self) -> f32 {
        let total_chapters = self.chapters.len().max(1) as f32;
        let chapter_frac = (self.page_index() as f32 + 1.0) / (self.page_count() as f32);
        ((self.chapter_index as f32 + chapter_frac) / total_chapters).clamp(0.0, 1.0)
    }

    pub fn turn_next(&mut self, swipe: Option<SwipeDirection>) -> PageTurnOutcome {
        let out = self.controller.turn_next(swipe, Instant::now());
        self.sync_unified_page_turn();
        out
    }

    pub fn turn_prev(&mut self, swipe: Option<SwipeDirection>) -> PageTurnOutcome {
        let out = self.controller.turn_prev(swipe, Instant::now());
        self.sync_unified_page_turn();
        out
    }

    /// Compute the deterministic layout-bound [`AnnotationPageKey`] for Scribe
    /// EMR ink strokes (`06-reader.md` §4.2).
    pub fn current_annotation_key(&self) -> Option<AnnotationPageKey> {
        let page = self.current_page()?;
        let sig = InkLayoutSignature {
            font_hash: match self.font_family {
                FontFamily::Serif => 1,
                FontFamily::Sans => 2,
            },
            font_size_px: self.font_size_px,
            line_height_tenths: self.line_height_tenths,
            margin_left: self.horiz_margin_px,
            margin_top: self.typography.margins.top,
            vertical: false,
            rotated_180: self.unified.panel.display.is_rotated_180(),
        };
        build_layout_bound_annotation_key(
            &self.book_id,
            self.chapter_index as usize,
            &self.source,
            &page,
            sig,
        )
    }

    pub fn save_ink_if_dirty(&mut self) {
        let _ = save_ink_if_dirty(&mut self.ink_store, &self.ink_path, false);
    }

    pub fn build_page_scene(&self) -> Option<PageScene> {
        let page = self.current_page()?;
        let inline_images = self.inline_images_for_current_page();
        Some(build_text_page_scene(
            page,
            Arc::clone(&self.source),
            self.layout_config,
            self.font_family,
            Some(Arc::clone(&self.rich_spans)),
            Some(inline_images),
        ))
    }

    pub fn toc_items(&self) -> Vec<TocItem> {
        self.chapters
            .iter()
            .map(|ch| {
                let meta = if ch.cached {
                    format!("#{}", ch.index + 1)
                } else {
                    i18n::format("online_chapter_tag", &[("index", (ch.index + 1).to_string())])
                };
                TocItem::new(ch.index as usize, ch.title.clone()).with_meta(meta)
            })
            .collect()
    }

    pub fn inline_images_for_current_page_vec(&self) -> Vec<InlineImageSlot> {
        let cur = self.page_index();
        self.inline_images
            .iter()
            .filter(|img| img.page_index == cur)
            .map(|img| InlineImageSlot {
                rect: img.rect,
                image: img.image.clone(),
                fit: ImageFit::Contain,
            })
            .collect()
    }

    pub fn inline_images_for_current_page(&self) -> Arc<[InlineImageSlot]> {
        if self.inline_images.is_empty() {
            return Arc::from([]);
        }
        Arc::from(self.inline_images_for_current_page_vec())
    }

    pub fn attach_inline_image(&mut self, image_id: &str, image: GrayImageRef) {
        let measurer = self.last_measurer.clone();
        self.attach_inline_image_inner(image_id, image, measurer);
    }

    pub fn attach_inline_image_with_measurer(
        &mut self,
        image_id: &str,
        image: GrayImageRef,
        measurer: Arc<dyn GlyphMeasurer + Send + Sync>,
    ) {
        self.attach_inline_image_inner(image_id, image, Some(measurer));
    }

    fn attach_inline_image_inner(
        &mut self,
        image_id: &str,
        image: GrayImageRef,
        measurer: Option<Arc<dyn GlyphMeasurer + Send + Sync>>,
    ) {
        self.decoded_inline_images
            .insert(image_id.to_owned(), image);
        if !self.image_anchors.is_empty()
            && !self.source.trim().is_empty()
            && let Some(measurer) = measurer
        {
            self.repaginate_for_inline_images(measurer);
        } else {
            self.recompute_inline_image_slots();
        }
    }

    fn repaginate_for_inline_images(&mut self, measurer: Arc<dyn GlyphMeasurer + Send + Sync>) {
        let cur_byte_start = self.current_byte_offset();
        let config = self.layout_config;
        self.last_measurer = Some(Arc::clone(&measurer));

        let adapter = ArcGlyphMeasurer(measurer);
        let block_specs = self.build_block_box_specs(&config);
        let doc = paginate_with_blocks(&self.source, &config, &adapter, &block_specs);
        let preserved_page = doc.page_for_byte_offset(cur_byte_start);
        self.record_placed_block_boxes_from_slice(&doc.pages);

        self.controller.set_chapter_count(self.chapters.len().max(1));
        let _ = self.controller.set_chapter_pages(
            self.chapter_index as usize,
            doc,
            Some(cur_byte_start),
            false,
            Instant::now(),
        );
        if self.controller.page_index() != preserved_page {
            let _ = self.controller.jump_to_page(preserved_page, Instant::now());
        }
        self.recompute_inline_image_slots();
        self.sync_unified_controller();
    }

    fn record_placed_block_boxes_from_slice(&mut self, pages: &[LaidOutPage]) {
        self.placed_block_boxes.clear();
        for page in pages {
            for &bx in &page.block_boxes {
                self.placed_block_boxes.push((page.page_index, bx));
            }
        }
    }

    fn record_placed_block_boxes_from_arcs(&mut self, pages: &[Arc<LaidOutPage>]) {
        self.placed_block_boxes.clear();
        for page in pages {
            for &bx in &page.block_boxes {
                self.placed_block_boxes.push((page.page_index, bx));
            }
        }
    }

    fn recompute_inline_image_slots(&mut self) {
        self.inline_images.clear();
        if self.decoded_inline_images.is_empty()
            || self.image_anchors.is_empty()
            || self.placed_block_boxes.is_empty()
        {
            return;
        }
        for &(page_index, bx) in &self.placed_block_boxes {
            let Some(anchor) = self.image_anchors.get(bx.tag as usize) else {
                continue;
            };
            let Some(img) = self.decoded_inline_images.get(&anchor.image_id) else {
                continue;
            };
            let x = bx.x.round().max(0.0) as i32;
            let y = bx.y.ceil().max(0.0) as i32;
            let w = bx.width.round().max(1.0) as i32;
            let bottom = (bx.y + bx.height).floor().max((y + 1) as f32) as i32;
            let h = (bottom - y).max(1);

            self.inline_images.push(ResolvedInlineImage {
                page_index,
                image_id: anchor.image_id.clone(),
                caption: anchor.caption.clone(),
                rect: RectI32::new(x, y, w, h),
                image: img.clone(),
            });
        }
    }

    pub fn inline_image_caption_on_current_page(&self, idx: usize) -> Option<String> {
        let cur = self.page_index();
        self.inline_images
            .iter()
            .filter(|img| img.page_index == cur)
            .nth(idx)
            .and_then(|img| (!img.caption.is_empty()).then(|| img.caption.clone()))
    }

    pub fn current_page_char_range(&self) -> (u32, u32) {
        let cur_char = self.current_char_offset();
        let page_end_char = self
            .current_page()
            .map(|p| {
                let mut end = p.byte_end.min(self.source.len());
                while end > 0 && !self.source.is_char_boundary(end) {
                    end -= 1;
                }
                self.source[..end].chars().count() as u32
            })
            .unwrap_or(cur_char);
        (cur_char, page_end_char)
    }

    pub fn current_page_excerpt(&self) -> String {
        let Some(page) = self.current_page() else {
            return String::new();
        };
        let mut start = page.byte_start.min(self.source.len());
        while start < self.source.len() && !self.source.is_char_boundary(start) {
            start += 1;
        }
        let mut end = page.byte_end.min(self.source.len());
        while end > start && !self.source.is_char_boundary(end) {
            end -= 1;
        }
        let raw = self.source[start..end].trim();
        let mut out = String::new();
        let mut prev_ws = false;
        let mut count = 0usize;
        for ch in raw.chars() {
            if ch.is_whitespace() {
                if !out.is_empty() && !prev_ws {
                    out.push(' ');
                    prev_ws = true;
                }
            } else {
                out.push(ch);
                prev_ws = false;
                count += 1;
                if count >= 32 {
                    break;
                }
            }
        }
        out.trim().to_owned()
    }

    pub fn page_index_for_char_offset(&self, char_offset: u32) -> usize {
        let target_byte = self.byte_offset_for_char(char_offset);
        let cur_page = self.page_index() as isize;
        let total = self.page_count();
        (0..total)
            .find(|&p| {
                self.controller.peek_page(p as isize - cur_page).is_some_and(|pg| {
                    if p + 1 < total {
                        target_byte >= pg.byte_start && target_byte < pg.byte_end
                    } else {
                        target_byte >= pg.byte_start && target_byte <= pg.byte_end
                    }
                })
            })
            .unwrap_or(0)
    }

    pub fn is_current_page_bookmarked(&self) -> bool {
        let (cur_char, page_end_char) = self.current_page_char_range();
        self.bookmarks.iter().any(|bm| {
            bm.chapter_index == self.chapter_index
                && bm.char_offset >= cur_char
                && bm.char_offset <= page_end_char
        })
    }
}

/// Render directly through `kindle_reader_kit::render_reader_view` when hosted
/// inside a `Ui<'_, ReaderAction>` context (shared KS1/KPW6 reader component).
pub fn render_unified_reader_view(
    ui: &mut Ui<'_, ReaderAction>,
    reader: &ReaderState,
    status: &SystemStatusSnapshot,
    discovered_fonts: &[ReaderFontEntry],
) {
    if let Some(scene) = reader.build_page_scene() {
        let toc = reader.toc_items();
        let extras = ReaderRenderExtras {
            status,
            author: (!reader.book_author.is_empty()).then_some(reader.book_author.as_str()),
            discovered_fonts,
            toast_msg: None,
        };
        render_reader_view(ui, &reader.unified, &scene, &toc, &extras, i18n::reader_strings());
    }
}

/// Render the complete WeRead reader screen:
/// 1. Unified `kindle_reader_kit::render_reader_view_mapped` (immersive text,
///    2x lightbox, top bar with search, 4-tab bottom bar, Display/Text/Thoughts
///    panels, TOC/Bookmarks left drawer, obstacle-aware toast).
/// 2. Reusable `render_reader_left_drawer` for WeRead's chapter thoughts drawer.
/// 3. Centered `modal_dialog` when tapping a dashed-underline sentence.
/// 4. In-book search overlay powered by `kindle_book_kit::search_chapters`.
#[allow(clippy::too_many_arguments)]
pub fn render_reader_screen(
    ui: &mut Ui<'_, Action>,
    reader: &ReaderState,
    status: &SystemStatusSnapshot,
    discovered_fonts: &[ReaderFontEntry],
    ime: &ImeController<ImeTarget>,
    dict: &Dictionary,
    toast_msg: Option<&str>,
) {
    let t = *ui.theme();
    let Some(scene) = reader.build_page_scene() else {
        ui.panel(
            LayoutStyle::fill()
                .with_align(Align::Center)
                .with_justify(Justify::Center),
            BoxStyle::solid(t.palette.paper),
            |ui| {
                let empty_msg = i18n::text("no_content");
                ui.text(
                    &empty_msg,
                    TextStyle::new(t.body_size, t.palette.secondary)
                        .with_align(TextAlign::Center),
                );
            },
        );
        return;
    };

    // Materialize TOC items only when the TOC drawer is active.
    let toc_storage;
    let toc: &[TocItem] = if is_toc_tab_active(&reader.unified) {
        toc_storage = reader.toc_items();
        &toc_storage
    } else {
        &[]
    };

    let show_thoughts_drawer = reader.chrome_visible
        && reader.sub_panel == ReaderSubPanel::Notes
        && reader.unified.lightbox().is_none()
        && !reader.in_book_search_open;
    let show_thought_modal =
        reader.active_thought_modal.is_some() && reader.unified.lightbox().is_none();
    let show_search = reader.in_book_search_open && reader.unified.lightbox().is_none();

    let extras = ReaderRenderExtras {
        status,
        author: (!reader.book_author.is_empty()).then_some(reader.book_author.as_str()),
        discovered_fonts,
        toast_msg: (!show_search).then_some(toast_msg).flatten(),
    };

    if !show_thoughts_drawer && !show_thought_modal && !show_search {
        render_reader_view_mapped(
            ui,
            &reader.unified,
            &scene,
            toc,
            &extras,
            i18n::reader_strings(),
            Action::Reader,
        );
        return;
    }

    ui.zstack(LayoutStyle::fill(), |ui| {
        render_reader_view_mapped(
            ui,
            &reader.unified,
            &scene,
            toc,
            &extras,
            i18n::reader_strings(),
            Action::Reader,
        );

        if show_thoughts_drawer {
            render_weread_thoughts_drawer(ui, reader, status);
        }

        if let Some(modal) = &reader.active_thought_modal
            && show_thought_modal
        {
            render_thought_detail_modal(ui, modal);
        }

        if show_search {
            render_in_book_search_overlay(ui, reader, status, ime, dict);
        }
    });
}

/// WeRead Chapter Thoughts & Highlights left drawer built with Kit's reusable
/// [`render_reader_left_drawer`] (Decision D2=C).
fn render_weread_thoughts_drawer(
    ui: &mut Ui<'_, Action>,
    reader: &ReaderState,
    status: &SystemStatusSnapshot,
) {
    let t = *ui.theme();
    let filtered = reader.filtered_chapter_annotations();
    let per_page = (reader_drawer_rows_per_page(&t) / 2).max(4);
    let total_pages = filtered.len().div_ceil(per_page).max(1);
    let page = reader.notes_page.min(total_pages - 1);
    let start = page * per_page;
    let end = (start + per_page).min(filtered.len());

    let drawer_sub = i18n::format(
        "weread_thoughts_drawer_sub_fmt",
        &[("count", filtered.len().to_string())],
    );
    let tab_all = i18n::text("weread_thoughts_filter_all");
    let tab_thoughts = i18n::text("weread_thoughts_filter_thoughts");
    let tab_highlights = i18n::text("weread_thoughts_filter_highlights");
    let active_idx = match reader.thoughts_filter {
        ThoughtsFilter::All => 0,
        ThoughtsFilter::Thoughts => 1,
        ThoughtsFilter::Highlights => 2,
    };

    ui.vstack(LayoutStyle::fill(), |ui| {
        status_bar(ui, status);
        render_reader_left_drawer(
            ui,
            &reader.chapter_title,
            &drawer_sub,
            Action::ReaderSetSubPanel(ReaderSubPanel::None),
            |ui| {
                tab_strip_styled(
                    ui,
                    &[
                        (
                            tab_all.as_str(),
                            Action::ReaderSetThoughtsFilter(ThoughtsFilter::All),
                        ),
                        (
                            tab_thoughts.as_str(),
                            Action::ReaderSetThoughtsFilter(ThoughtsFilter::Thoughts),
                        ),
                        (
                            tab_highlights.as_str(),
                            Action::ReaderSetThoughtsFilter(ThoughtsFilter::Highlights),
                        ),
                    ],
                    active_idx,
                    false,
                    Some(if t.scribe { 96 } else { 80 }),
                );

                ui.vstack(LayoutStyle::fill().with_gap(0), |ui| {
                    if filtered.is_empty() {
                        let empty_t = i18n::text("weread_thoughts_empty_title");
                        let empty_d = i18n::text("weread_thoughts_empty_desc");
                        let sync_lbl = i18n::text("weread_thoughts_sync_btn");
                        empty_state(
                            ui,
                            IconId::List,
                            &empty_t,
                            Some(&empty_d),
                            reader
                                .can_sync_thoughts
                                .then_some((sync_lbl.as_str(), Action::SyncChapterSocial)),
                        );
                    } else {
                        for (idx, ann) in filtered[start..end].iter().enumerate() {
                            if idx > 0 {
                                ui.panel(
                                    LayoutStyle::fill_width()
                                        .with_height(Size::Fixed(t.rule_width)),
                                    BoxStyle::solid(t.palette.weak_line),
                                    |_| {},
                                );
                            }
                            let quote = if ann.quote.trim().is_empty() {
                                ann.note.as_str()
                            } else {
                                ann.quote.as_str()
                            };
                            let has_note = !ann.note.trim().is_empty();
                            let row_h = if has_note {
                                t.row_two_line_height + 24
                            } else {
                                t.row_two_line_height
                            };
                            let row = ui.panel(
                                LayoutStyle::fill_width()
                                    .with_height(Size::Fixed(row_h))
                                    .with_padding(Edges::vh(t.gap_sm, t.gap_sm)),
                                BoxStyle::solid(t.palette.paper),
                                |ui| {
                                    ui.vstack(
                                        LayoutStyle::fill()
                                            .with_justify(Justify::Center)
                                            .with_gap(4),
                                        |ui| {
                                            ui.text_with_layout(
                                                quote,
                                                TextStyle::new(
                                                    t.caption_size,
                                                    if has_note {
                                                        t.palette.secondary
                                                    } else {
                                                        t.palette.ink
                                                    },
                                                )
                                                .with_max_lines(2),
                                                LayoutStyle::fill_width(),
                                            );
                                            if has_note {
                                                ui.text_with_layout(
                                                    &ann.note,
                                                    TextStyle::new(t.body_size, t.palette.ink)
                                                        .with_max_lines(2),
                                                    LayoutStyle::fill_width(),
                                                );
                                            }
                                        },
                                    );
                                },
                            );
                            ui.on_touch(
                                row,
                                Action::ReaderJumpPosition {
                                    chapter_index: ann.chapter_index,
                                    char_offset: ann.start,
                                },
                                PressStyle::InvertBinary,
                            );
                        }
                    }
                });

                if total_pages > 1 {
                    pager(
                        ui,
                        page + 1,
                        total_pages,
                        false,
                        (page > 0).then(|| Action::ReaderNotesPage(page - 1)),
                        None,
                        (page + 1 < total_pages).then(|| Action::ReaderNotesPage(page + 1)),
                    );
                }
            },
        );
    });
}

/// Centered modal shown when tapping a dashed-underline sentence in immersive reading.
fn render_thought_detail_modal(ui: &mut Ui<'_, Action>, modal: &ActiveThoughtModal) {
    let title = i18n::text("weread_thoughts_modal_title");
    let body = if modal.quote.trim().is_empty() {
        modal.note.clone()
    } else if modal.note.trim().is_empty() {
        format!("「{}」", modal.quote.trim())
    } else {
        format!("「{}」\n\n{}", modal.quote.trim(), modal.note.trim())
    };
    let all_lbl = i18n::text("weread_thoughts_chapter_all");
    let close_lbl = i18n::shell_strings().common.close.clone();
    modal_backdrop(ui, Some(Action::ReaderCloseThoughtModal), |ui| {
        modal_dialog(
            ui,
            &title,
            &body,
            Some((all_lbl.as_str(), Action::ReaderOpenThoughtsDrawerFromModal)),
            Some((close_lbl.as_str(), Action::ReaderCloseThoughtModal)),
        );
    });
}

/// Full-viewport in-book search overlay backed by `kindle_book_kit::search_chapters`.
fn render_in_book_search_overlay(
    ui: &mut Ui<'_, Action>,
    reader: &ReaderState,
    status: &SystemStatusSnapshot,
    ime: &ImeController<ImeTarget>,
    dict: &Dictionary,
) {
    let t = *ui.theme();
    let keyboard_open = ime.is_open() && ime.active_target == Some(ImeTarget::InBookSearch);
    let per_page: usize = if t.scribe {
        if keyboard_open { 6 } else { 11 }
    } else if keyboard_open {
        3
    } else {
        7
    };
    let total_pages = reader.in_book_search_hits.len().div_ceil(per_page).max(1);
    let page = reader.in_book_search_page.min(total_pages - 1);
    let start = page * per_page;
    let end = (start + per_page).min(reader.in_book_search_hits.len());

    ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
        status_bar(ui, status);

        // Header: Back + text_input + Search action button.
        let search_btn_lbl = i18n::text("search");
        ui.panel(
            LayoutStyle::fill_width()
                .with_height(Size::Fixed(t.header_height))
                .with_padding(Edges::vh(0, t.margin)),
            BoxStyle::solid(t.palette.paper),
            |ui| {
                ui.hstack(
                    LayoutStyle::fill()
                        .with_align(Align::Center)
                        .with_gap(t.gap_sm),
                    |ui| {
                        bar_button(
                            ui,
                            &i18n::reader_strings().back,
                            Some(IconId::Back),
                            false,
                            Action::ReaderCloseInBookSearch,
                        );
                        let comp = (keyboard_open && !ime.input.composition.is_empty())
                            .then_some(ime.input.composition.as_str());
                        ui.vstack(LayoutStyle::fill_width(), |ui| {
                            text_input(
                                ui,
                                &reader.in_book_search_input,
                                comp,
                                Some(IconId::Search),
                                Action::ReaderFocusInBookSearch,
                                Some(Action::ReaderClearInBookSearch),
                            );
                        });
                        action_button(
                            ui,
                            &search_btn_lbl,
                            None,
                            true,
                            true,
                            Some(Action::ReaderExecuteInBookSearch),
                        );
                    },
                );
            },
        );
        ui.panel(
            LayoutStyle::fill_width().with_height(Size::Fixed(t.control_border)),
            BoxStyle::solid(t.palette.ink),
            |_| {},
        );

        // Hit list.
        ui.vstack(
            LayoutStyle::fill().with_padding(Edges::vh(t.gap_sm, t.margin)),
            |ui| {
                if reader.in_book_search_hits.is_empty() {
                    let empty_msg = if reader.in_book_search_input.is_empty() {
                        i18n::text("weread_in_book_search_placeholder")
                    } else {
                        i18n::text("weread_in_book_search_empty")
                    };
                    empty_state(ui, IconId::Search, &empty_msg, None, None::<(&str, Action)>);
                } else {
                    for (idx, hit) in reader.in_book_search_hits[start..end].iter().enumerate() {
                        if idx > 0 {
                            ui.panel(
                                LayoutStyle::fill_width().with_height(Size::Fixed(t.rule_width)),
                                BoxStyle::solid(t.palette.weak_line),
                                |_| {},
                            );
                        }
                        let ch_title = reader
                            .chapters
                            .iter()
                            .find(|c| c.index as usize == hit.chapter_index)
                            .map(|c| c.title.clone())
                            .unwrap_or_else(|| {
                                i18n::format(
                                    "chapter_label",
                                    &[("index", (hit.chapter_index + 1).to_string())],
                                )
                            });
                        let snippet = format!("{}{}{}", hit.prefix, hit.matched, hit.suffix);
                        let row = ui.panel(
                            LayoutStyle::fill_width()
                                .with_height(Size::Fixed(t.row_two_line_height))
                                .with_padding(Edges::vh(t.gap_sm, t.gap_sm)),
                            BoxStyle::solid(t.palette.paper),
                            |ui| {
                                ui.vstack(
                                    LayoutStyle::fill()
                                        .with_justify(Justify::Center)
                                        .with_gap(2),
                                    |ui| {
                                        ui.text(
                                            &ch_title,
                                            TextStyle::new(t.meta_size, t.palette.muted)
                                                .with_max_lines(1),
                                        );
                                        ui.text_with_layout(
                                            &snippet,
                                            TextStyle::new(t.body_size, t.palette.ink)
                                                .with_max_lines(1),
                                            LayoutStyle::fill_width(),
                                        );
                                    },
                                );
                            },
                        );
                        ui.on_touch(
                            row,
                            Action::ReaderJumpInBookHit {
                                chapter_index: hit.chapter_index as u32,
                                byte_offset: hit.byte_offset,
                            },
                            PressStyle::InvertBinary,
                        );
                    }
                }
            },
        );

        if keyboard_open {
            touch_keyboard(
                ui,
                ime,
                dict,
                &i18n::shell_strings().ui.keyboard,
                &search_btn_lbl,
                Action::Keyboard,
            );
        } else if total_pages > 1 {
            pager(
                ui,
                page + 1,
                total_pages,
                false,
                (page > 0).then(|| Action::ReaderInBookSearchPage(page - 1)),
                None,
                (page + 1 < total_pages).then(|| Action::ReaderInBookSearchPage(page + 1)),
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use kindle_eink_ui::SurfaceClass;
    use kindle_text_layout::EstimateMeasurer;

    #[test]
    fn html_inline_image_slots_never_overlap_laid_out_text_lines() {
        let html = concat!(
            "<html><body>",
            "<h1>Illustrated Chapter</h1>",
            "<p>Opening paragraph one with enough text to verify vertical spacing above the figure.</p>",
            "<p>Opening paragraph two right before the inline illustration.</p>",
            "<img src=\"https://res.weread.qq.com/demo/fig1.jpg\" alt=\"Figure 1\"/>",
            "<p>Following paragraph one immediately after the inline illustration.</p>",
            "<p>Following paragraph two verifying subsequent lines sit strictly below the box.</p>",
            "</body></html>",
        );

        for profile in [DeviceProfile::Scribe, DeviceProfile::Paperwhite6] {
            let dir = tempfile::tempdir().expect("tempdir");
            let theme = ThemeMetrics::for_profile(profile, false);
            let measurer: Arc<dyn GlyphMeasurer + Send + Sync> = Arc::new(EstimateMeasurer);

            let mut reader = ReaderState::empty(profile, dir.path());
            reader.book_id = "book-inline-overlap".to_owned();
            reader.set_chapter_content(Some(html), "fallback", &theme);
            let _ = reader.repaginate(&theme, Arc::clone(&measurer), Some(0));

            assert_eq!(reader.image_anchors.len(), 1);
            let line_h = reader.layout_config.line_height();

            let initial_page = reader.current_page().expect("initial page");
            assert_eq!(initial_page.block_boxes.len(), 1);
            let placeholder_box = initial_page.block_boxes[0];
            for line in &initial_page.lines {
                let line_top = line.y;
                let line_bot = line.y + line_h;
                let box_top = placeholder_box.y;
                let box_bot = placeholder_box.y + placeholder_box.height;
                assert!(line_bot <= box_top + 0.01 || line_top >= box_bot - 0.01);
            }

            let img_id = reader.image_anchors[0].image_id.clone();
            let decoded = GrayImageRef::from_vec(
                vec![180u8; 480 * 240],
                480,
                240,
                42,
                SurfaceClass::PhotoRaw,
            );
            reader.attach_inline_image_with_measurer(&img_id, decoded, Arc::clone(&measurer));

            let mut total_slots = 0usize;
            let mut saw_above_and_below = false;
            for page_idx in 0..reader.page_count() {
                let _ = reader.controller.jump_to_page(page_idx, Instant::now());
                let page = reader.current_page().expect("page");
                let slots = reader.inline_images_for_current_page_vec();
                total_slots += slots.len();

                for slot in &slots {
                    let slot_top = slot.rect.y as f32;
                    let slot_bot = (slot.rect.y + slot.rect.h) as f32;
                    assert!(slot.rect.w > 0 && slot.rect.h > 0);
                    let mut has_line_above = false;
                    let mut has_line_below = false;

                    for line in &page.lines {
                        let line_top = line.y;
                        let line_bot = line.y + line_h;
                        assert!(line_bot <= slot_top + 0.01 || line_top >= slot_bot - 0.01);
                        if line_bot <= slot_top + 0.01 {
                            has_line_above = true;
                        }
                        if line_top >= slot_bot - 0.01 {
                            has_line_below = true;
                        }
                    }
                    if has_line_above && has_line_below {
                        saw_above_and_below = true;
                    }
                }
            }

            assert_eq!(total_slots, 1);
            assert!(saw_above_and_below);
        }
    }
}

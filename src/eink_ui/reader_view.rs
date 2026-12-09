//! Unified `kindle-reader-kit` + `kindle-book-kit` E-ink reader state and view:
//! - True zero-copy `Arc<LaidOutPage>` inside `PageScene::Composite` (zero
//!   `(*page).clone()` and single-pass pagination — no redundant
//!   `paginate_rich_blocks` pass on HTML chapters).
//! - Shared `kindle_reader_kit::ReaderController` with `ControlProfile::Text`,
//!   `ReaderControlPanel`, unified `ImageLightboxState`, session duration timer,
//!   and `ReaderExtensionSlot`s (`thoughts`, `highlights`, `statistics`).
//! - Background `ChapterPrelayoutWorker` supporting both plain-text AND HTML
//!   chapters pre-parsed off the UI thread.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use chrono::Utc;
use kindle_book_kit::{
    AnnotationPageKey, BookReaderController, ChapterPrelayoutWorker, FlushReason, FontChoice,
    InkAnnotationStore, PageTurnOutcome, PrelayoutKey, ProgressFlushPolicy, ReaderMargins,
    ReaderTypographyPrefs, page_anchor_hash,
};
use kindle_eink_ui::{
    Align, BoxStyle, CatalogEntry, Edges, FontFamily, Gray, GrayImageRef, IconId, ImageFit,
    InlineImageSlot, Justify, LayoutStyle, PressStyle, RectI32, RichTextSpan, Size, TextAlign,
    TextSpanStyle, TextStyle, ThemeMetrics, Ui, action_button, catalog_shell, frontlight_panel,
    icon_button, page_bar, reader_header, reader_toolbar, refresh_policy_panel, segmented_control,
    slider, toggle_row,
};
use kindle_hw::refresh::SwipeDirection;
use kindle_hw::refresh_policy::RefreshPreset;
use kindle_reader_kit::{
    CompositePageScene, ControlProfile, ImageLightboxState, PageScene, ReaderAction,
    ReaderController, ReaderExtensionSlot, ReaderPanelTab, SlotPlacement, TextControlState,
    TocItem, render_reader_view,
};
use kindle_text_layout::{GlyphMeasurer, LaidOutPage, LayoutConfig, RichBlock, SpanStyle, paginate};

use crate::article::ArticleDocument;
use crate::domain::{Annotation, Bookmark, Chapter};
use crate::i18n;

use super::Action;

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
    Extensions,
}

impl ReaderSubPanel {
    pub const fn to_reader_panel_tab(self) -> ReaderPanelTab {
        match self {
            Self::None => ReaderPanelTab::None,
            Self::Toc => ReaderPanelTab::Toc,
            Self::Notes => ReaderPanelTab::Bookmarks,
            Self::Frontlight | Self::RefreshPolicy => ReaderPanelTab::Display,
            Self::Typography => ReaderPanelTab::ModeSettings,
            Self::Extensions => ReaderPanelTab::Extensions,
        }
    }

    pub const fn from_reader_panel_tab(tab: ReaderPanelTab) -> Self {
        match tab {
            ReaderPanelTab::None => Self::None,
            ReaderPanelTab::Toc => Self::Toc,
            ReaderPanelTab::Bookmarks => Self::Notes,
            ReaderPanelTab::Display => Self::Frontlight,
            ReaderPanelTab::ModeSettings => Self::Typography,
            ReaderPanelTab::Extensions => Self::Extensions,
        }
    }
}

/// Bridge adapting `Arc<dyn GlyphMeasurer + Send + Sync>` to `GlyphMeasurer`.
#[derive(Clone)]
pub struct ArcMeasurer(pub Arc<dyn GlyphMeasurer + Send + Sync>);

impl GlyphMeasurer for ArcMeasurer {
    #[inline]
    fn advance(&self, ch: char, font_size: f32) -> f32 {
        self.0.advance(ch, font_size)
    }

    #[inline]
    fn kerning(&self, left: char, right: char, font_size: f32) -> f32 {
        self.0.kerning(left, right, font_size)
    }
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

/// Default WeRead extension slots registered inside `ReaderControlPanel`.
pub fn default_weread_extension_slots() -> Vec<ReaderExtensionSlot> {
    vec![
        ReaderExtensionSlot::new("thoughts", "想法").with_placement(SlotPlacement::TopBar),
        ReaderExtensionSlot::new("highlights", "划线").with_placement(SlotPlacement::Panel),
        ReaderExtensionSlot::new("statistics", "统计").with_placement(SlotPlacement::Panel),
    ]
}

/// Paginated state for the active book and chapter in the native reader,
/// unifying `kindle_reader_kit::ReaderController` (controls, lightbox, session
/// timer, extension slots, `PageScene::Composite`) with `kindle_book_kit`
/// (`BookReaderController` zero-copy `Arc<LaidOutPage>` storage,
/// `ChapterPrelayoutWorker`, and `InkAnnotationStore`).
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
    /// Byte ranges `(byte_start, byte_end)` per page for O(pages) single-pass
    /// inline image anchoring without any second `paginate_rich_blocks` pass.
    page_byte_ranges: Vec<(usize, usize)>,

    pub unified: ReaderController,
    pub controller: BookReaderController,
    pub typography: ReaderTypographyPrefs,
    pub prelayout: Option<ChapterPrelayoutWorker>,
    pub prelayout_family: Option<FontFamily>,
    pub preparsed_neighbors: HashMap<u32, ParsedChapterContent>,
    pub ink_store: InkAnnotationStore,
    pub ink_path: PathBuf,
    pub layout_config: LayoutConfig,

    pub chrome_visible: bool,
    pub sub_panel: ReaderSubPanel,
    pub toc_page: usize,
    pub notes_page: usize,
    pub bookmarks: Vec<Bookmark>,
    pub annotations: Vec<Annotation>,

    // Real active reading session tracking (for SQLite `reading_sessions` and `report_progress`).
    pub session_id: String,
    pub session_started_utc: Option<i64>,
    pub last_reported_elapsed_secs: u64,

    // Typography controls mirrored into both `typography` and `unified.panel.profile`.
    pub font_family: FontFamily,
    pub font_size_px: u16,
    /// Line height in tenths (`13..=22` -> `1.3..=2.2`).
    pub line_height_tenths: u16,
    /// Horizontal reading margin in logical pixels (`16..=72`).
    pub horiz_margin_px: u16,
    /// Whether print-grade CJK/Latin typography is enabled.
    pub print_typography: bool,
    pub last_viewport: (u32, u32),
}

impl ReaderState {
    pub fn empty(scribe: bool, data_dir: &Path) -> Self {
        let logical_w = if scribe { 930 } else { 632 };
        let mut typography = ReaderTypographyPrefs::for_viewport(logical_w);
        let font_size_px = if scribe { 24 } else { 20 };
        let horiz_margin_px = if scribe { 44 } else { 24 };
        let v_margin = if scribe { 36 } else { 24 };
        typography.set_font_size(f32::from(font_size_px));
        typography.set_line_height(1.6);
        typography.margins = ReaderMargins {
            top: v_margin,
            right: horiz_margin_px,
            bottom: v_margin,
            left: horiz_margin_px,
        };
        typography.set_print_grade(true);

        let mut text_ctrl = TextControlState::for_viewport(logical_w);
        text_ctrl.set_font_size(f32::from(font_size_px));
        text_ctrl.set_line_height(1.6);
        text_ctrl.margins = typography.margins;
        text_ctrl.cjk_squeeze = true;

        let mut unified = ReaderController::new(
            "",
            "",
            ControlProfile::Text(text_ctrl),
            Instant::now(),
        );
        unified.panel.extensions = default_weread_extension_slots();

        let ink_path = data_dir.join("ink-annotations.kink");
        let ink_store = InkAnnotationStore::load_or_empty(&ink_path).unwrap_or_default();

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
            page_byte_ranges: Vec::new(),
            unified,
            controller: BookReaderController::new("", 0, ProgressFlushPolicy::default()),
            typography,
            prelayout: None,
            prelayout_family: None,
            preparsed_neighbors: HashMap::new(),
            ink_store,
            ink_path,
            layout_config: LayoutConfig::default(),
            chrome_visible: false,
            sub_panel: ReaderSubPanel::None,
            toc_page: 0,
            notes_page: 0,
            bookmarks: Vec::new(),
            annotations: Vec::new(),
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
        if theme.scribe { 36 } else { 24 }
    }

    /// Synchronize flat typography fields into both [`ReaderTypographyPrefs`]
    /// and `unified.panel.profile` (`ControlProfile::Text`), then compute the
    /// [`LayoutConfig`] for `theme`.
    pub fn build_layout_config(&mut self, theme: &ThemeMetrics) -> LayoutConfig {
        let v_margin = Self::vertical_margin_px(theme);
        let h_margin = self.horiz_margin_px.clamp(12, 96);
        let font_choice = match self.font_family {
            FontFamily::Serif => FontChoice::Songti,
            FontFamily::Sans => FontChoice::Heiti,
        };
        let font_size = f32::from(self.font_size_px.clamp(14, 40));
        let line_height = f32::from(self.line_height_tenths.clamp(12, 24)) / 10.0;
        let margins = ReaderMargins {
            top: v_margin,
            right: h_margin,
            bottom: v_margin,
            left: h_margin,
        };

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
        }
        self.unified.panel.display.dark_mode = theme.dark_surface;

        self.typography
            .to_layout_config(theme.logical_width as f32, theme.logical_height as f32, None)
    }

    /// Sync chapter/page/chrome metadata into the unified `ReaderController`.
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
            self.current_annotation_key()
                .map_or(0, |k| k.page_anchor),
        );
        self.unified.set_chrome_visible(self.chrome_visible);
        if self.chrome_visible {
            self.unified.panel.active_tab = self.sub_panel.to_reader_panel_tab();
        }
        self.unified.panel.toc_page = self.toc_page;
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
        let needs_spawn =
            self.prelayout.is_none() || self.prelayout_family != Some(self.font_family);
        if needs_spawn {
            let worker = ChapterPrelayoutWorker::new(Arc::new(ArcMeasurer(measurer)), 3);
            self.prelayout = Some(worker);
            self.prelayout_family = Some(self.font_family);
        }
        self.prelayout.as_ref().expect("prelayout worker spawned")
    }

    /// Drop any pre-laid-out chapters (e.g. after typography changes or before honest benchmarks).
    pub fn clear_prelayout_cache(&self) {
        if let Some(worker) = &self.prelayout {
            worker.cancel_pending();
            worker.clear_ready();
        }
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
        self.controller = BookReaderController::new(book_id, chapter_count, policy);
        let profile = self.unified.panel.profile.clone();
        let display = self.unified.panel.display;
        let mut unified = ReaderController::new(book_id, book_title, profile, now);
        unified.panel.display = display;
        unified.panel.extensions = default_weread_extension_slots();
        unified.set_flush_policy(policy);
        self.unified = unified;
        let started_utc = Utc::now().timestamp();
        self.session_started_utc = Some(started_utc);
        self.session_id = format!("rs-{book_id}-{started_utc}");
        self.last_reported_elapsed_secs = 0;
        self.preparsed_neighbors.clear();
        self.decoded_inline_images.clear();
        self.inline_images.clear();
        self.image_anchors.clear();
        self.page_byte_ranges.clear();
        self.clear_prelayout_cache();
    }

    /// Total active reading seconds accumulated in the current book session
    /// (excludes paused/sleep intervals via `ReaderController::elapsed_secs`).
    pub fn active_reading_elapsed_secs(&self, now: Instant) -> u64 {
        self.unified.elapsed_secs(now)
    }

    /// Compute `(total_session_seconds, delta_since_last_report)` and advance
    /// the reported watermark.
    pub fn take_reading_elapsed_delta(&mut self, now: Instant) -> (u64, u32) {
        let total = self.unified.elapsed_secs(now);
        let delta = total.saturating_sub(self.last_reported_elapsed_secs);
        self.last_reported_elapsed_secs = total;
        (total, delta.min(u32::MAX as u64) as u32)
    }

    /// Pause active reading timer (e.g. when entering sleep cover).
    pub fn pause_reading_session(&mut self, now: Instant) {
        self.unified.pause_session(now);
    }

    /// Resume active reading timer (e.g. when waking back into `Screen::Reader`).
    pub fn resume_reading_session(&mut self, now: Instant) {
        self.unified.resume_session(now);
    }

    /// Install an already-parsed chapter content (e.g. produced off the UI
    /// thread by `BackendWorker` for HTML pre-layout).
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
        self.rebuild_rich_spans(parsed.base_spans, theme);
    }

    /// Prepare rich-text blocks, flattened text, byte-range spans, and inline
    /// image anchors from optional chapter HTML and fallback plain text.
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

    /// Rebuild `rich_spans` overlaying saved user annotations (highlights/thoughts)
    /// for the active chapter onto `base_spans`.
    pub fn refresh_annotation_spans(&mut self, theme: &ThemeMetrics) {
        let base = self.base_spans.clone();
        self.rebuild_rich_spans(base, theme);
    }

    fn rebuild_rich_spans(&mut self, mut spans: Vec<RichTextSpan>, theme: &ThemeMetrics) {
        for ann in &self.annotations {
            if ann.chapter_index != self.chapter_index || ann.end <= ann.start {
                continue;
            }
            let b_start = self.byte_offset_for_char(ann.start);
            let b_end = self.byte_offset_for_char(ann.end);
            if b_start < b_end {
                spans.push(RichTextSpan::new(
                    b_start,
                    b_end,
                    TextSpanStyle {
                        underline: true,
                        dashed_underline: !ann.note.is_empty(),
                        highlight_bg: Some(theme.palette.pale),
                        ..TextSpanStyle::default()
                    },
                ));
            }
        }
        spans.sort_by_key(|s| (s.byte_start, s.byte_end));
        self.rich_spans = Arc::from(spans);
    }

    /// Install pre-laid-out `Arc<LaidOutPage>` pages from `ChapterPrelayoutWorker`
    /// with zero re-layout and zero page cloning.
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
        self.page_byte_ranges = pages
            .iter()
            .map(|p| (p.byte_start, p.byte_end))
            .collect();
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

    /// Single-pass re-pagination of `self.source` for `theme` using `measurer`,
    /// eliminating the redundant double `paginate` + `paginate_rich_blocks` pass.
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

        let adapter = ArcMeasurer(measurer);
        let doc = paginate(&self.source, &config, &adapter);
        self.page_byte_ranges = doc
            .pages
            .iter()
            .map(|p| (p.byte_start, p.byte_end))
            .collect();

        self.layout_config = config;
        self.last_viewport = (theme.logical_width, theme.logical_height);
        self.controller.set_chapter_count(self.chapters.len().max(1));
        let flush = self.controller.set_chapter_pages(
            self.chapter_index as usize,
            doc,
            Some(prev_byte),
            false,
            Instant::now(),
        );
        self.recompute_inline_image_slots();
        self.sync_unified_controller();
        flush
    }

    /// Enqueue neighboring chapters (`next`, then `prev`) into the background
    /// [`ChapterPrelayoutWorker`] so crossing chapter boundaries is instant.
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

    /// Enqueue a single pre-parsed neighbor chapter (including HTML chapters
    /// pre-parsed off the UI thread) into [`ChapterPrelayoutWorker`].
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

    /// Try to consume an already pre-laid-out chapter from `ChapterPrelayoutWorker`.
    pub fn take_prelaid_chapter(
        &self,
        chapter_index: u32,
        theme: &ThemeMetrics,
    ) -> Option<kindle_book_kit::PrelayoutChapter> {
        let worker = self.prelayout.as_ref()?;
        let key = PrelayoutKey {
            chapter_index: chapter_index as usize,
            layout_fingerprint: self.layout_fingerprint(theme),
        };
        worker.take_ready(key)
    }

    #[inline]
    pub fn page_index(&self) -> usize {
        self.controller.page_index()
    }

    #[inline]
    pub fn page_count(&self) -> usize {
        self.controller.page_count().max(1)
    }

    /// Borrow the active page via O(1) `Arc` refcount bump (zero line cloning).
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

    /// Turn one page forward via [`BookReaderController::turn_next`].
    pub fn turn_next(&mut self, swipe: Option<SwipeDirection>) -> PageTurnOutcome {
        let out = self.controller.turn_next(swipe, Instant::now());
        self.sync_unified_controller();
        out
    }

    /// Turn one page backward via [`BookReaderController::turn_prev`].
    pub fn turn_prev(&mut self, swipe: Option<SwipeDirection>) -> PageTurnOutcome {
        let out = self.controller.turn_prev(swipe, Instant::now());
        self.sync_unified_controller();
        out
    }

    /// Compute the deterministic [`AnnotationPageKey`] for the active reader
    /// page so Scribe Wacom EMR ink strokes bind stably to `(book, chapter, text)`.
    pub fn current_annotation_key(&self) -> Option<AnnotationPageKey> {
        if self.book_id.is_empty() {
            return None;
        }
        let page = self.current_page()?;
        let start = page.byte_start.min(self.source.len());
        let end = page.byte_end.min(self.source.len()).max(start);
        let anchor = if start < end
            && self.source.is_char_boundary(start)
            && self.source.is_char_boundary(end)
        {
            page_anchor_hash(&self.source[start..end])
        } else {
            start as u64
        };
        Some(AnnotationPageKey::new(
            self.book_id.clone(),
            self.chapter_index as usize,
            anchor,
        ))
    }

    /// Persist dirty EMR ink annotations atomically to `<data_dir>/ink-annotations.kink`.
    pub fn save_ink_if_dirty(&mut self) {
        if self.ink_store.is_dirty() {
            let _ = self.ink_store.save_atomic(&self.ink_path, false);
        }
    }

    /// Build a zero-copy `PageScene::Composite` carrying `Arc<LaidOutPage>`,
    /// rich spans, and inline illustration slots for the active page.
    pub fn build_page_scene(&self) -> Option<PageScene> {
        let page = self.current_page()?;
        let inline_images = self.inline_images_for_current_page_vec();
        let comp = CompositePageScene::new(
            page,
            Arc::clone(&self.source),
            self.layout_config,
            self.font_family,
        )
        .with_spans(Arc::clone(&self.rich_spans))
        .with_inline_images(inline_images);
        Some(PageScene::Composite(comp))
    }

    /// Build `Vec<TocItem>` for `kindle_reader_kit::render_reader_view`.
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

    /// Inline image slots anchored to the current page (as `Vec<InlineImageSlot>`).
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

    /// Inline image slots anchored to the current page (as `Arc<[InlineImageSlot]>`).
    pub fn inline_images_for_current_page(&self) -> Arc<[InlineImageSlot]> {
        Arc::from(self.inline_images_for_current_page_vec())
    }

    /// Attach a decoded inline image (received off-thread from `BackendWorker`)
    /// to its matching single-pass anchor slot(s).
    pub fn attach_inline_image(&mut self, image_id: &str, image: GrayImageRef) {
        self.decoded_inline_images
            .insert(image_id.to_owned(), image);
        self.recompute_inline_image_slots();
    }

    fn recompute_inline_image_slots(&mut self) {
        self.inline_images.clear();
        if self.decoded_inline_images.is_empty() || self.image_anchors.is_empty() {
            return;
        }
        let max_w = (self.layout_config.width.round() as i32).max(120);
        let max_h = ((self.layout_config.height * 0.42).round() as i32).max(96);
        let page_h = (self.layout_config.height.round() as i32).max(200);

        let mut per_page_stack: HashMap<usize, i32> = HashMap::new();
        for anchor in &self.image_anchors {
            let Some(img) = self.decoded_inline_images.get(&anchor.image_id) else {
                continue;
            };
            let page_index = self.page_index_for_byte(anchor.byte_offset);
            let iw = (img.width.max(1) as i32).min(max_w);
            let ih = ((img.height as i64 * iw as i64) / (img.width.max(1) as i64))
                .clamp(64, max_h as i64) as i32;
            let x = ((max_w - iw) / 2).max(0);
            let cursor = per_page_stack
                .entry(page_index)
                .or_insert_with(|| ((page_h - ih) / 2).max(24));
            let y = (*cursor).min((page_h - ih).max(0));
            *cursor = y + ih + 12;

            self.inline_images.push(ResolvedInlineImage {
                page_index,
                image_id: anchor.image_id.clone(),
                caption: anchor.caption.clone(),
                rect: RectI32::new(x, y, iw, ih),
                image: img.clone(),
            });
        }
    }

    fn page_index_for_byte(&self, byte_offset: usize) -> usize {
        for (idx, &(start, end)) in self.page_byte_ranges.iter().enumerate() {
            if byte_offset >= start && byte_offset <= end {
                return idx;
            }
        }
        self.page_byte_ranges.len().saturating_sub(1)
    }

    /// Return the caption of the `idx`-th inline illustration on the active page.
    pub fn inline_image_caption_on_current_page(&self, idx: usize) -> Option<String> {
        let cur = self.page_index();
        self.inline_images
            .iter()
            .filter(|img| img.page_index == cur)
            .nth(idx)
            .and_then(|img| (!img.caption.is_empty()).then(|| img.caption.clone()))
    }

    pub fn is_current_page_bookmarked(&self) -> bool {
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
        self.bookmarks.iter().any(|bm| {
            bm.chapter_index == self.chapter_index
                && bm.char_offset >= cur_char
                && bm.char_offset <= page_end_char
        })
    }
}

/// Render directly through `kindle_reader_kit::render_reader_view` when hosted
/// inside a `Ui<'_, ReaderAction>` context (shared KSC/KPW6 reader component).
pub fn render_unified_reader_view(ui: &mut Ui<'_, ReaderAction>, reader: &ReaderState) {
    if let Some(scene) = reader.build_page_scene() {
        let toc = reader.toc_items();
        render_reader_view(ui, &reader.unified, &scene, &toc);
    }
}

/// Render the complete reader screen as a unified `ZStack` backed by
/// `PageScene::Composite` (true zero-copy `Arc<LaidOutPage>`), shared
/// `ImageLightboxState`, `ReaderControlPanel`, and `ReaderExtensionSlot`s.
#[allow(clippy::too_many_arguments)]
pub fn render_reader_screen(
    ui: &mut Ui<'_, Action>,
    reader: &ReaderState,
    dark_mode: bool,
    brightness: u8,
    warmth: u8,
    supports_warmth: bool,
    refresh_preset: RefreshPreset,
    full_refresh_every: u32,
    toast_msg: Option<&str>,
) {
    let t = *ui.theme();

    if reader.sub_panel == ReaderSubPanel::Toc && reader.unified.lightbox().is_none() {
        render_toc_overlay(ui, reader);
        return;
    }

    let v_margin = ReaderState::vertical_margin_px(&t);
    let h_margin = reader.horiz_margin_px.clamp(12, 96);
    let scene = reader.build_page_scene();

    ui.zstack(LayoutStyle::fill(), |ui| {
        // 1. Base PageScene::Composite viewport with TRUE zero-copy `Arc<LaidOutPage>`.
        ui.panel(
            LayoutStyle::fill().with_padding(Edges::vh(v_margin, h_margin)),
            BoxStyle::solid(t.palette.paper),
            |ui| {
                if let Some(PageScene::Composite(comp)) = scene {
                    ui.rich_text_page(
                        Arc::clone(&comp.source),
                        Arc::clone(&comp.page),
                        comp.layout_config,
                        comp.font,
                        t.palette.ink,
                        Some(t.palette.paper),
                        Arc::clone(&comp.spans),
                        Arc::from(comp.inline_images.as_slice()),
                        LayoutStyle::fill(),
                    );
                } else {
                    let empty_msg = i18n::text("no_content");
                    ui.text(
                        &empty_msg,
                        TextStyle::new(t.body_size, t.palette.secondary)
                            .with_align(TextAlign::Center),
                    );
                }
            },
        );

        // 2. Unified ImageLightbox overlay (shared zoom/pan/rerasterize pipeline).
        if let Some(lb) = reader.unified.lightbox() {
            render_lightbox_overlay(ui, lb);
            return;
        }

        // 3. Partial-dirty chrome overlay (header + optional control panel + toolbar).
        if reader.chrome_visible {
            let subtitle = format!(
                "{}  ({}/{})",
                reader.chapter_title,
                reader.page_index() + 1,
                reader.page_count()
            );
            let pct = (reader.progress_ratio() * 100.0).round() as u32;
            let page_label = format!(
                "{}% ({}/{})",
                pct,
                reader.page_index() + 1,
                reader.page_count()
            );
            let bookmarked = reader.is_current_page_bookmarked();
            let fallback_title = i18n::text("reading_current");
            let header_title = if reader.book_title.is_empty() {
                fallback_title.as_str()
            } else {
                reader.book_title.as_str()
            };

            let lbl_toc = i18n::text("catalog");
            let lbl_typo = i18n::text("typography");
            let lbl_light = i18n::text("brightness");
            let lbl_refresh = i18n::text("refresh_label");
            let lbl_notes = i18n::text("notes");

            ui.vstack(
                LayoutStyle::fill().with_justify(Justify::SpaceBetween),
                |ui| {
                    reader_header(
                        ui,
                        header_title,
                        Some(&subtitle),
                        Action::BackToLibrary,
                        Some((bookmarked, Action::ReaderToggleBookmark)),
                        Some(Action::ReaderSetSubPanel(ReaderSubPanel::Extensions)),
                    );

                    ui.vstack(LayoutStyle::fill_width(), |ui| {
                        match reader.sub_panel {
                            ReaderSubPanel::None | ReaderSubPanel::Toc => {}
                            ReaderSubPanel::Typography => {
                                render_typography_panel(ui, reader, dark_mode);
                            }
                            ReaderSubPanel::Frontlight => {
                                frontlight_panel(
                                    ui,
                                    brightness,
                                    warmth,
                                    supports_warmth,
                                    Action::SetBrightness,
                                    Action::SetWarmth,
                                    Action::ApplyFrontlightPreset,
                                    Some(Action::ReaderSetSubPanel(ReaderSubPanel::None)),
                                );
                            }
                            ReaderSubPanel::RefreshPolicy => {
                                refresh_policy_panel(
                                    ui,
                                    refresh_preset,
                                    full_refresh_every,
                                    Action::SetRefreshPreset,
                                    Action::SetFullRefreshCadence,
                                    Some(Action::ManualCleanFlash),
                                    Some(Action::ReaderSetSubPanel(ReaderSubPanel::None)),
                                );
                            }
                            ReaderSubPanel::Notes => {
                                render_reader_notes_panel(ui, reader);
                            }
                            ReaderSubPanel::Extensions => {
                                render_extensions_panel(ui, reader);
                            }
                        }

                        reader_toolbar(
                            ui,
                            &[
                                (
                                    IconId::Toc,
                                    lbl_toc.as_str(),
                                    reader.sub_panel == ReaderSubPanel::Toc,
                                    Action::ReaderSetSubPanel(ReaderSubPanel::Toc),
                                ),
                                (
                                    IconId::Sliders,
                                    lbl_typo.as_str(),
                                    reader.sub_panel == ReaderSubPanel::Typography,
                                    Action::ReaderSetSubPanel(ReaderSubPanel::Typography),
                                ),
                                (
                                    IconId::Light,
                                    lbl_light.as_str(),
                                    reader.sub_panel == ReaderSubPanel::Frontlight,
                                    Action::ReaderSetSubPanel(ReaderSubPanel::Frontlight),
                                ),
                                (
                                    IconId::Refresh,
                                    lbl_refresh.as_str(),
                                    reader.sub_panel == ReaderSubPanel::RefreshPolicy,
                                    Action::ReaderSetSubPanel(ReaderSubPanel::RefreshPolicy),
                                ),
                                (
                                    IconId::Bookmark,
                                    lbl_notes.as_str(),
                                    reader.sub_panel == ReaderSubPanel::Notes,
                                    Action::ReaderSetSubPanel(ReaderSubPanel::Notes),
                                ),
                            ],
                            reader.progress_ratio(),
                            &page_label,
                        );
                    });
                },
            );
        }

        if let Some(msg) = toast_msg {
            ui.vstack(
                LayoutStyle::fill()
                    .with_align(Align::Center)
                    .with_justify(Justify::End)
                    .with_padding(Edges::new(0, 0, t.toolbar_height + 56, 0)),
                |ui| {
                    kindle_eink_ui::toast(ui, msg);
                },
            );
        }
    });
}

fn render_lightbox_overlay(ui: &mut Ui<'_, Action>, lb: &ImageLightboxState) {
    let t = *ui.theme();
    let zoom_text = format!("{:.0}%", lb.zoom_pan.zoom * 100.0);
    let caption = lb.caption.as_deref().unwrap_or("Image Viewer");
    let target_w = t
        .logical_width
        .saturating_sub(u32::from(t.margin) * 2)
        .max(64);
    let target_h = t
        .logical_height
        .saturating_sub(u32::from(t.header_height) + u32::from(t.toolbar_height) + 32)
        .max(64);
    let view_img = lb.render_image(target_w, target_h);

    ui.modal_barrier(
        LayoutStyle::fill(),
        BoxStyle::solid(t.palette.paper),
        None,
        |ui| {
            ui.vstack(LayoutStyle::fill(), |ui| {
                ui.panel(
                    LayoutStyle::fill_width()
                        .with_height(Size::Fixed(t.header_height))
                        .with_padding(Edges::vh(0, t.gap_md)),
                    BoxStyle::bordered(Some(t.palette.paper), t.palette.ink, t.control_border),
                    |ui| {
                        ui.hstack(
                            LayoutStyle::fill()
                                .with_align(Align::Center)
                                .with_gap(t.gap_sm),
                            |ui| {
                                ui.text_with_layout(
                                    caption,
                                    TextStyle::new(t.heading_size, t.palette.ink)
                                        .with_bold(true)
                                        .with_max_lines(1),
                                    LayoutStyle::fill_width(),
                                );
                                ui.text_with_layout(
                                    &zoom_text,
                                    TextStyle::new(t.caption_size, t.palette.secondary)
                                        .with_bold(true)
                                        .with_align(TextAlign::Center),
                                    LayoutStyle::fixed(64, t.touch),
                                );
                                action_button(
                                    ui,
                                    "-",
                                    None,
                                    false,
                                    lb.is_zoomed(),
                                    Some(Action::Reader(ReaderAction::LightboxZoomStep(-1))),
                                );
                                action_button(
                                    ui,
                                    "1:1",
                                    None,
                                    false,
                                    lb.is_zoomed(),
                                    Some(Action::Reader(ReaderAction::LightboxResetZoom)),
                                );
                                action_button(
                                    ui,
                                    "+",
                                    None,
                                    false,
                                    lb.zoom_pan.zoom < 2.99,
                                    Some(Action::Reader(ReaderAction::LightboxZoomStep(1))),
                                );
                                icon_button(
                                    ui,
                                    IconId::Close,
                                    false,
                                    Action::Reader(ReaderAction::CloseLightbox),
                                );
                            },
                        );
                    },
                );

                ui.panel(
                    LayoutStyle::fill().with_padding(Edges::all(t.gap_md)),
                    BoxStyle::solid(t.palette.paper),
                    |ui| {
                        ui.image(view_img, ImageFit::Contain, LayoutStyle::fill());
                    },
                );
            });
        },
    );
}

fn render_extensions_panel(ui: &mut Ui<'_, Action>, reader: &ReaderState) {
    let t = *ui.theme();
    let title = i18n::text("highlights_thoughts");

    ui.panel(
        LayoutStyle::fill_width()
            .with_padding(Edges::all(t.margin))
            .with_gap(t.gap_md),
        BoxStyle::bordered(Some(t.palette.paper), t.palette.ink, t.popup_border),
        |ui| {
            ui.hstack(
                LayoutStyle::fill_width()
                    .with_align(Align::Center)
                    .with_justify(Justify::SpaceBetween),
                |ui| {
                    ui.text(
                        &title,
                        TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
                    );
                    icon_button(
                        ui,
                        IconId::Close,
                        false,
                        Action::ReaderSetSubPanel(ReaderSubPanel::None),
                    );
                },
            );

            ui.hstack(
                LayoutStyle::fill_width()
                    .with_align(Align::Center)
                    .with_gap(t.gap_md),
                |ui| {
                    for slot in &reader.unified.panel.extensions {
                        let icon = match slot.id.as_str() {
                            "thoughts" | "highlights" => Some(IconId::Bookmark),
                            "statistics" => Some(IconId::List),
                            _ => Some(IconId::More),
                        };
                        action_button(
                            ui,
                            &slot.label,
                            icon,
                            slot.active,
                            true,
                            Some(Action::Reader(ReaderAction::Extension(slot.id.clone()))),
                        );
                    }
                },
            );
        },
    );
}

fn render_toc_overlay(ui: &mut Ui<'_, Action>, reader: &ReaderState) {
    let t = *ui.theme();
    let per_page = if t.scribe { 14 } else { 10 };
    let total_chapters = reader.chapters.len();
    let total_pages = total_chapters.div_ceil(per_page).max(1);
    let page = reader.toc_page.min(total_pages - 1);
    let start = page * per_page;
    let end = (start + per_page).min(total_chapters);

    let meta_strings: Vec<String> = reader.chapters[start..end]
        .iter()
        .map(|ch| {
            if ch.cached {
                format!("#{}", ch.index + 1)
            } else {
                i18n::format("online_chapter_tag", &[("index", (ch.index + 1).to_string())])
            }
        })
        .collect();

    let entries: Vec<CatalogEntry<'_, Action>> = reader.chapters[start..end]
        .iter()
        .enumerate()
        .map(|(i, ch)| CatalogEntry {
            title: &ch.title,
            meta: Some(&meta_strings[i]),
            current: ch.index == reader.chapter_index,
            action: Action::ReaderJumpChapter(ch.index),
        })
        .collect();

    let title = i18n::text("catalog");
    catalog_shell(
        ui,
        &title,
        &entries,
        page + 1,
        total_pages,
        Action::ReaderSetSubPanel(ReaderSubPanel::None),
        (page > 0).then(|| Action::ReaderTocPage(page - 1)),
        (page + 1 < total_pages).then(|| Action::ReaderTocPage(page + 1)),
    );
}

fn render_typography_panel(ui: &mut Ui<'_, Action>, reader: &ReaderState, dark_mode: bool) {
    let t = *ui.theme();
    let font_label = format!("{} px", reader.font_size_px);
    let lh_label = format!("{:.1}x", f32::from(reader.line_height_tenths) / 10.0);
    let margin_label = format!("{} px", reader.horiz_margin_px);

    let panel_title = i18n::text("typography");
    let song_lbl = i18n::text("song_font_short");
    let hei_lbl = i18n::text("hei_font_short");
    let font_size_lbl = i18n::text("font_size");
    let line_spacing_lbl = i18n::text("line_spacing");
    let margin_lbl = i18n::text("margin");
    let print_lbl = i18n::text("print_typography");
    let print_hint = i18n::text("print_typography_hint");
    let dark_lbl = i18n::text("night_mode");
    let dark_hint = i18n::text("dark_mode_hint");

    ui.panel(
        LayoutStyle::fill_width()
            .with_padding(Edges::all(t.margin))
            .with_gap(t.gap_md),
        BoxStyle::bordered(Some(t.palette.paper), t.palette.ink, t.popup_border),
        |ui| {
            ui.hstack(
                LayoutStyle::fill_width()
                    .with_align(Align::Center)
                    .with_justify(Justify::SpaceBetween),
                |ui| {
                    ui.text(
                        &panel_title,
                        TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
                    );
                    icon_button(
                        ui,
                        IconId::Close,
                        false,
                        Action::ReaderSetSubPanel(ReaderSubPanel::None),
                    );
                },
            );

            segmented_control(
                ui,
                &[
                    (
                        song_lbl.as_str(),
                        Action::ReaderSetFontFamily(FontFamily::Serif),
                    ),
                    (
                        hei_lbl.as_str(),
                        Action::ReaderSetFontFamily(FontFamily::Sans),
                    ),
                ],
                if reader.font_family == FontFamily::Serif {
                    0
                } else {
                    1
                },
            );

            slider(
                ui,
                &font_size_lbl,
                i32::from(reader.font_size_px),
                16,
                38,
                2,
                Some(&font_label),
                |v| Action::ReaderSetFontSize(v.clamp(16, 38) as u16),
            );

            slider(
                ui,
                &line_spacing_lbl,
                i32::from(reader.line_height_tenths),
                13,
                22,
                1,
                Some(&lh_label),
                |v| Action::ReaderSetLineHeight(v.clamp(13, 22) as u16),
            );

            slider(
                ui,
                &margin_lbl,
                i32::from(reader.horiz_margin_px),
                16,
                64,
                8,
                Some(&margin_label),
                |v| Action::ReaderSetMargin(v.clamp(16, 64) as u16),
            );

            toggle_row(
                ui,
                &print_lbl,
                Some(&print_hint),
                reader.print_typography,
                Action::ReaderTogglePrintTypography,
            );

            toggle_row(
                ui,
                &dark_lbl,
                Some(&dark_hint),
                dark_mode,
                Action::ToggleDarkMode,
            );
        },
    );
}

fn render_reader_notes_panel(ui: &mut Ui<'_, Action>, reader: &ReaderState) {
    let t = *ui.theme();
    let per_page = if t.scribe { 5 } else { 4 };
    let total_items = reader.bookmarks.len() + reader.annotations.len();
    let total_pages = total_items.div_ceil(per_page).max(1);
    let page = reader.notes_page.min(total_pages - 1);
    let start = page * per_page;
    let end = (start + per_page).min(total_items);

    let title = i18n::text("my_notes");
    let mark_btn_lbl = if reader.is_current_page_bookmarked() {
        i18n::text("remove_bookmark")
    } else {
        i18n::text("add_bookmark")
    };
    let empty_lbl = i18n::text("no_annotations");

    ui.panel(
        LayoutStyle::fill_width()
            .with_padding(Edges::all(t.margin))
            .with_gap(t.gap_sm),
        BoxStyle::bordered(Some(t.palette.paper), t.palette.ink, t.popup_border),
        |ui| {
            ui.hstack(
                LayoutStyle::fill_width()
                    .with_align(Align::Center)
                    .with_justify(Justify::SpaceBetween),
                |ui| {
                    ui.text(
                        &title,
                        TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
                    );
                    ui.hstack(
                        LayoutStyle::default()
                            .with_align(Align::Center)
                            .with_gap(t.gap_sm),
                        |ui| {
                            action_button(
                                ui,
                                &mark_btn_lbl,
                                Some(IconId::Bookmark),
                                false,
                                true,
                                Some(Action::ReaderToggleBookmark),
                            );
                            icon_button(
                                ui,
                                IconId::Close,
                                false,
                                Action::ReaderSetSubPanel(ReaderSubPanel::None),
                            );
                        },
                    );
                },
            );

            if total_items == 0 {
                ui.panel(
                    LayoutStyle::fill_width().with_padding(Edges::vh(t.gap_md, t.gap_sm)),
                    BoxStyle::solid(t.palette.pale),
                    |ui| {
                        ui.text(
                            &empty_lbl,
                            TextStyle::new(t.caption_size, t.palette.secondary),
                        );
                    },
                );
            } else {
                for idx in start..end {
                    if idx < reader.bookmarks.len() {
                        let bm = &reader.bookmarks[idx];
                        let title = if bm.label.is_empty() {
                            i18n::format(
                                "bookmark_label",
                                &[("index", (bm.chapter_index + 1).to_string())],
                            )
                        } else {
                            bm.label.clone()
                        };
                        let meta = i18n::format(
                            "chapter_label",
                            &[("index", (bm.chapter_index + 1).to_string())],
                        );
                        let row = ui.panel(
                            LayoutStyle::fill_width()
                                .with_height(Size::Fixed(t.touch))
                                .with_padding(Edges::vh(4, t.gap_md)),
                            BoxStyle::bordered(
                                Some(t.palette.paper),
                                t.palette.weak_line,
                                t.rule_width,
                            ),
                            |ui| {
                                ui.hstack(
                                    LayoutStyle::fill()
                                        .with_align(Align::Center)
                                        .with_justify(Justify::SpaceBetween)
                                        .with_gap(t.gap_sm),
                                    |ui| {
                                        ui.icon(IconId::Bookmark, t.icon_size, t.palette.ink, true);
                                        ui.text_with_layout(
                                            &title,
                                            TextStyle::new(t.body_size, t.palette.ink)
                                                .with_max_lines(1),
                                            LayoutStyle::fill_width(),
                                        );
                                        ui.text(
                                            &meta,
                                            TextStyle::new(t.meta_size, t.palette.muted),
                                        );
                                    },
                                );
                            },
                        );
                        ui.on_touch(
                            row,
                            Action::ReaderJumpPosition {
                                chapter_index: bm.chapter_index,
                                char_offset: bm.char_offset,
                            },
                            PressStyle::InvertBinary,
                        );
                    } else {
                        let ann = &reader.annotations[idx - reader.bookmarks.len()];
                        let text = if ann.note.is_empty() {
                            ann.quote.as_str()
                        } else {
                            ann.note.as_str()
                        };
                        let meta = i18n::format(
                            "chapter_label",
                            &[("index", (ann.chapter_index + 1).to_string())],
                        );
                        let row = ui.panel(
                            LayoutStyle::fill_width()
                                .with_height(Size::Fixed(t.touch))
                                .with_padding(Edges::vh(4, t.gap_md)),
                            BoxStyle::bordered(
                                Some(t.palette.pale),
                                t.palette.weak_line,
                                t.rule_width,
                            ),
                            |ui| {
                                ui.hstack(
                                    LayoutStyle::fill()
                                        .with_align(Align::Center)
                                        .with_justify(Justify::SpaceBetween)
                                        .with_gap(t.gap_sm),
                                    |ui| {
                                        ui.text_with_layout(
                                            text,
                                            TextStyle::new(t.caption_size, t.palette.ink)
                                                .with_max_lines(1),
                                            LayoutStyle::fill_width(),
                                        );
                                        ui.text(
                                            &meta,
                                            TextStyle::new(t.meta_size, t.palette.muted),
                                        );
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
            }

            if total_pages > 1 {
                page_bar(
                    ui,
                    page + 1,
                    total_pages,
                    (page > 0).then(|| Action::ReaderNotesPage(page - 1)),
                    (page + 1 < total_pages).then(|| Action::ReaderNotesPage(page + 1)),
                );
            }
        },
    );
}

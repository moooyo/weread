//! Direct `kindle_text_layout` reader pagination and unified `ZStack` reader
//! screen (text canvas + partial-dirty chrome overlay + TOC / Typography /
//! Frontlight / Refresh / Notes sub-panels).

use std::sync::Arc;

use kindle_eink_ui::{
    Align, BoxStyle, CatalogEntry, Edges, FontFamily, IconId, Justify, LayoutStyle, PressStyle,
    Size, TextAlign, TextStyle, ThemeMetrics, Ui, action_button, catalog_shell, frontlight_panel,
    icon_button, page_bar, reader_header, reader_toolbar, refresh_policy_panel, segmented_control,
    slider, toggle_row,
};
use kindle_hw::refresh_policy::RefreshPreset;
use kindle_text_layout::{DocumentPages, GlyphMeasurer, LaidOutPage, LayoutConfig, paginate};

use crate::domain::{Annotation, Bookmark, Chapter};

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
}

/// Bridge adapting `Arc<dyn GlyphMeasurer + Send + Sync>` to `&impl GlyphMeasurer`.
struct ArcMeasurer(Arc<dyn GlyphMeasurer + Send + Sync>);

impl GlyphMeasurer for ArcMeasurer {
    #[inline]
    fn advance(&self, ch: char, font_size: f32) -> f32 {
        self.0.advance(ch, font_size)
    }
}

/// Paginated state for the active book and chapter in the native reader.
pub struct ReaderState {
    pub book_id: String,
    pub book_title: String,
    pub book_author: String,
    pub chapters: Vec<Chapter>,
    pub chapter_index: u32,
    pub chapter_title: String,
    pub source: Arc<str>,
    pub pages: DocumentPages,
    pub layout_config: LayoutConfig,
    pub page_index: usize,
    pub chrome_visible: bool,
    pub sub_panel: ReaderSubPanel,
    pub toc_page: usize,
    pub notes_page: usize,
    pub bookmarks: Vec<Bookmark>,
    pub annotations: Vec<Annotation>,
    // Typography settings (logical pixels / tenths).
    pub font_family: FontFamily,
    pub font_size_px: u16,
    /// Line height in tenths (`13..=22` -> `1.3..=2.2`).
    pub line_height_tenths: u16,
    /// Horizontal reading margin in logical pixels (`16..=72`).
    pub horiz_margin_px: u16,
    /// Whether print-grade CJK/Latin typography (punctuation compression,
    /// CJK-Latin spacing, hanging punctuation, optimal line breaks) is enabled.
    pub print_typography: bool,
    pub last_viewport: (u32, u32),
}

impl ReaderState {
    pub fn empty(scribe: bool) -> Self {
        Self {
            book_id: String::new(),
            book_title: String::new(),
            book_author: String::new(),
            chapters: Vec::new(),
            chapter_index: 0,
            chapter_title: String::new(),
            source: Arc::from(""),
            pages: DocumentPages {
                pages: Vec::new(),
                total_bytes: 0,
            },
            layout_config: LayoutConfig::default(),
            page_index: 0,
            chrome_visible: false,
            sub_panel: ReaderSubPanel::None,
            toc_page: 0,
            notes_page: 0,
            bookmarks: Vec::new(),
            annotations: Vec::new(),
            font_family: FontFamily::Serif,
            font_size_px: if scribe { 24 } else { 20 },
            line_height_tenths: 16,
            horiz_margin_px: if scribe { 44 } else { 24 },
            print_typography: true,
            last_viewport: (0, 0),
        }
    }

    pub fn vertical_margin_px(theme: &ThemeMetrics) -> u16 {
        if theme.scribe { 36 } else { 24 }
    }

    /// Re-paginate `self.source` for `viewport` `(logical_w, logical_h)` using
    /// `measurer`, keeping the current byte offset anchored on screen.
    pub fn repaginate(
        &mut self,
        theme: &ThemeMetrics,
        measurer: Arc<dyn GlyphMeasurer + Send + Sync>,
        target_byte_offset: Option<usize>,
    ) {
        let prev_byte = target_byte_offset.unwrap_or_else(|| self.current_byte_offset());
        let v_margin = Self::vertical_margin_px(theme);
        let h_margin = self.horiz_margin_px.clamp(12, 96);
        let text_w = (theme.logical_width as i32 - 2 * i32::from(h_margin)).max(120) as f32;
        let text_h = (theme.logical_height as i32 - 2 * i32::from(v_margin)).max(120) as f32;

        let print_typography = self.print_typography;
        let config = LayoutConfig {
            width: text_w,
            height: text_h,
            first_page_height: None,
            font_size: f32::from(self.font_size_px.clamp(14, 40)),
            line_height_multiplier: f32::from(self.line_height_tenths.clamp(12, 24)) / 10.0,
            paragraph_spacing: f32::from(self.font_size_px) * 0.45,
            first_line_indent_em: 2.0,
            justify: true,
            prevent_orphans: true,
            letter_spacing_em: 0.0,
            punctuation_compression: print_typography,
            cjk_latin_spacing: print_typography,
            hanging_punctuation: print_typography,
            optimal_line_break: print_typography,
        };

        let body: &str = if self.source.trim().is_empty() {
            "No cached chapter content available."
        } else {
            &self.source
        };
        if self.source.trim().is_empty() {
            self.source = Arc::from(body);
        }

        let pages = paginate(&self.source, &config, &ArcMeasurer(measurer));
        let next_page = pages.page_for_byte_offset(prev_byte);
        self.layout_config = config;
        self.pages = pages;
        self.page_index = next_page.min(self.pages.page_count().saturating_sub(1));
        self.last_viewport = (theme.logical_width, theme.logical_height);
    }

    pub fn page_count(&self) -> usize {
        self.pages.page_count().max(1)
    }

    pub fn current_page(&self) -> Option<&LaidOutPage> {
        self.pages.page(self.page_index)
    }

    pub fn current_byte_offset(&self) -> usize {
        self.current_page().map_or(0, |p| p.byte_start)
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
        let chapter_frac = (self.page_index as f32 + 1.0) / (self.page_count() as f32);
        ((self.chapter_index as f32 + chapter_frac) / total_chapters).clamp(0.0, 1.0)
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

/// Render the complete reader screen as a unified `ZStack`:
/// - Bottom layer: direct `TextPage` node (never rebuilt as a bitmap side-channel).
/// - Top layer: optional `reader_header` + `reader_toolbar` chrome or sub-panel.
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

    if reader.sub_panel == ReaderSubPanel::Toc {
        render_toc_overlay(ui, reader);
        return;
    }

    let v_margin = ReaderState::vertical_margin_px(&t);
    let h_margin = reader.horiz_margin_px.clamp(12, 96);

    ui.zstack(LayoutStyle::fill(), |ui| {
        // Bottom layer: crisp paginated TextPage filling the viewport.
        ui.panel(
            LayoutStyle::fill().with_padding(Edges::vh(v_margin, h_margin)),
            BoxStyle::solid(t.palette.paper),
            |ui| {
                if let Some(page) = reader.current_page() {
                    ui.text_page(
                        Arc::clone(&reader.source),
                        page.clone(),
                        reader.layout_config,
                        reader.font_family,
                        t.palette.ink,
                        Some(t.palette.paper),
                        LayoutStyle::fill(),
                    );
                } else {
                    ui.text(
                        "No cached content for this chapter.",
                        TextStyle::new(t.body_size, t.palette.secondary)
                            .with_align(TextAlign::Center),
                    );
                }
            },
        );

        // Top layer: partial-dirty chrome overlay (header + optional sub-panel + toolbar).
        if reader.chrome_visible {
            let subtitle = format!(
                "{}  ({}/{})",
                reader.chapter_title,
                reader.page_index + 1,
                reader.page_count()
            );
            let pct = (reader.progress_ratio() * 100.0).round() as u32;
            let page_label = format!("{}% ({}/{})", pct, reader.page_index + 1, reader.page_count());
            let bookmarked = reader.is_current_page_bookmarked();

            ui.vstack(
                LayoutStyle::fill().with_justify(Justify::SpaceBetween),
                |ui| {
                    reader_header(
                        ui,
                        if reader.book_title.is_empty() {
                            "Reader"
                        } else {
                            &reader.book_title
                        },
                        Some(&subtitle),
                        Action::BackToLibrary,
                        Some((bookmarked, Action::ReaderToggleBookmark)),
                        Some(Action::ReaderSetSubPanel(ReaderSubPanel::Notes)),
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
                        }

                        reader_toolbar(
                            ui,
                            &[
                                (
                                    IconId::Toc,
                                    "TOC",
                                    reader.sub_panel == ReaderSubPanel::Toc,
                                    Action::ReaderSetSubPanel(ReaderSubPanel::Toc),
                                ),
                                (
                                    IconId::Sliders,
                                    "Aa",
                                    reader.sub_panel == ReaderSubPanel::Typography,
                                    Action::ReaderSetSubPanel(ReaderSubPanel::Typography),
                                ),
                                (
                                    IconId::Light,
                                    "Light",
                                    reader.sub_panel == ReaderSubPanel::Frontlight,
                                    Action::ReaderSetSubPanel(ReaderSubPanel::Frontlight),
                                ),
                                (
                                    IconId::Refresh,
                                    "Refresh",
                                    reader.sub_panel == ReaderSubPanel::RefreshPolicy,
                                    Action::ReaderSetSubPanel(ReaderSubPanel::RefreshPolicy),
                                ),
                                (
                                    IconId::Bookmark,
                                    "Notes",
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
                format!("#{} (online)", ch.index + 1)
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

    catalog_shell(
        ui,
        "Table of Contents",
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
                        "Typography & Display",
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
                    ("Serif", Action::ReaderSetFontFamily(FontFamily::Serif)),
                    ("Sans", Action::ReaderSetFontFamily(FontFamily::Sans)),
                ],
                if reader.font_family == FontFamily::Serif {
                    0
                } else {
                    1
                },
            );

            slider(
                ui,
                "Font Size",
                i32::from(reader.font_size_px),
                16,
                38,
                2,
                Some(&font_label),
                |v| Action::ReaderSetFontSize(v.clamp(16, 38) as u16),
            );

            slider(
                ui,
                "Line Height",
                i32::from(reader.line_height_tenths),
                13,
                22,
                1,
                Some(&lh_label),
                |v| Action::ReaderSetLineHeight(v.clamp(13, 22) as u16),
            );

            slider(
                ui,
                "Horizontal Margin",
                i32::from(reader.horiz_margin_px),
                16,
                64,
                8,
                Some(&margin_label),
                |v| Action::ReaderSetMargin(v.clamp(16, 64) as u16),
            );

            toggle_row(
                ui,
                "Print Typography",
                Some("Punctuation squeeze, CJK-Latin spacing & hanging"),
                reader.print_typography,
                Action::ReaderTogglePrintTypography,
            );

            toggle_row(
                ui,
                "Dark Mode",
                Some("Invert paper and ink tones for low-light reading"),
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
                        "Bookmarks & Notes",
                        TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
                    );
                    ui.hstack(
                        LayoutStyle::default()
                            .with_align(Align::Center)
                            .with_gap(t.gap_sm),
                        |ui| {
                            action_button(
                                ui,
                                if reader.is_current_page_bookmarked() {
                                    "Remove Mark"
                                } else {
                                    "Add Mark"
                                },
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
                    LayoutStyle::fill_width()
                        .with_padding(Edges::vh(t.gap_md, t.gap_sm)),
                    BoxStyle::solid(t.palette.pale),
                    |ui| {
                        ui.text(
                            "No bookmarks or highlights for this book yet.",
                            TextStyle::new(t.caption_size, t.palette.secondary),
                        );
                    },
                );
            } else {
                for idx in start..end {
                    if idx < reader.bookmarks.len() {
                        let bm = &reader.bookmarks[idx];
                        let title = if bm.label.is_empty() {
                            format!("Bookmark - Ch. {}", bm.chapter_index + 1)
                        } else {
                            bm.label.clone()
                        };
                        let meta = format!("Ch. {}  offset {}", bm.chapter_index + 1, bm.char_offset);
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
                        let meta = format!("Ch. {}", ann.chapter_index + 1);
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

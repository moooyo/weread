//! Zero-Slint native Kindle E-ink frontend (`weread`) built directly on
//! `kindle-eink-ui`, `kindle_fonts::SharedAssetStore`, and `weread`'s core
//! modules (`domain`, `store`, `demo`, `preferences`, `statistics`,
//! `importer`, `session`, `cache`).

pub mod covers;
pub mod fonts;
pub mod reader_view;
pub mod screens;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::Result;
use chrono::Utc;
use kindle_eink_ui::{
    AdmissionPolicy, AppContext, EinkApp, FontFamily, FrontlightControl, Gesture, GrayImageRef,
    KeyboardAction, KeyboardOutcome, RefreshIntent, TextInputState, ThemeMetrics, Ui,
};
use kindle_hw::frontlight::LightCapabilities;
use kindle_hw::profile::DeviceProfile;
use kindle_hw::refresh::SwipeDirection;
use kindle_hw::refresh_policy::{RefreshPolicyConfig, RefreshPreset};
use kindle_ime::{Dictionary, ImeController};
use kindle_text_layout::GlyphMeasurer;

use crate::demo;
use crate::domain::{
    Annotation, Book, BookMetadata, Bookmark, Chapter, ReadingPosition, StorageSummary,
};
use crate::importer;
use crate::preferences::{self, AppPreferences};
use crate::session::SessionFile;
use crate::statistics::{self, Report};
use crate::store::Store;

use covers::{CoverCache, build_qr_image};
use fonts::{LoadedFonts, load_shared_fonts};
use reader_view::{ReaderState, ReaderSubPanel, render_reader_screen};

/// Startup configuration for [`WereadEinkApp`].
#[derive(Clone, Debug)]
pub struct EinkAppConfig {
    pub data_dir: PathBuf,
    pub profile: DeviceProfile,
    pub demo: bool,
    pub offline: bool,
    pub initial_screen: Screen,
}

impl Default for EinkAppConfig {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("/tmp/weread-eink-data"),
            profile: DeviceProfile::Scribe,
            demo: false,
            offline: false,
            initial_screen: Screen::Library,
        }
    }
}

/// Top-level screens implemented by the native `kindle-eink-ui` frontend.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Screen {
    #[default]
    Library,
    Bookstore,
    Detail,
    Reader,
    Auth,
    Auxiliary,
    SleepCover,
}

impl Screen {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "library" | "shelf" => Some(Self::Library),
            "bookstore" | "search" => Some(Self::Bookstore),
            "detail" => Some(Self::Detail),
            "reader" => Some(Self::Reader),
            "auth" | "login" => Some(Self::Auth),
            "notes" | "stats" | "statistics" | "settings" | "profile" | "aux" => {
                Some(Self::Auxiliary)
            }
            "sleep" | "sleep-cover" => Some(Self::SleepCover),
            _ => None,
        }
    }
}

/// Bottom navigation tabs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NavTab {
    #[default]
    Library,
    Bookstore,
    Notes,
    Profile,
}

/// Bookshelf filter chips.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LibraryFilter {
    #[default]
    All,
    Reading,
    Unread,
    Local,
}

/// Bookshelf sort order.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LibrarySort {
    #[default]
    Recent,
    Title,
    Progress,
}

/// Auxiliary sub-tabs (Notes / Statistics / Settings).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AuxTab {
    Notes,
    #[default]
    Statistics,
    Settings,
}

/// IME target identifier inside `kindle_ime::ImeController`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImeTarget {
    Search,
}

/// Aggregated note/bookmark item shown in the Auxiliary Notes tab.
#[derive(Clone, Debug)]
pub struct NoteEntry {
    pub book_id: String,
    pub book_title: String,
    pub chapter_index: u32,
    pub location: String,
    pub excerpt: String,
}

/// Application semantic actions routed through `EinkApp::update`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    // Navigation
    SelectNavTab(NavTab),
    BackToLibrary,
    OpenBookDetail(String),
    OpenReaderForBook {
        book_id: String,
        chapter_index: Option<u32>,
    },
    OpenAuth,
    SelectAuxTab(AuxTab),
    WarmStartupDeferred,
    EnterSleepCover,
    ExitSleepCover,

    // Library
    SetLibraryFilter(LibraryFilter),
    SetLibrarySort(LibrarySort),
    ToggleSortPopover,
    SetLibraryPage(usize),

    // Bookstore / Search & IME
    FocusSearchInput,
    ClearSearchInput,
    ApplyRecentQuery(String),
    ExecuteSearch,
    SetSearchPage(usize),
    Keyboard(KeyboardAction),

    // Book Detail
    ToggleDetailShelf,

    // Reader
    ReaderNextPage {
        swipe: Option<SwipeDirection>,
    },
    ReaderPrevPage {
        swipe: Option<SwipeDirection>,
    },
    ReaderToggleChrome,
    ReaderSetSubPanel(ReaderSubPanel),
    ReaderTocPage(usize),
    ReaderNotesPage(usize),
    ReaderJumpChapter(u32),
    ReaderJumpPosition {
        chapter_index: u32,
        char_offset: u32,
    },
    ReaderToggleBookmark,
    ReaderSetFontFamily(FontFamily),
    ReaderSetFontSize(u16),
    ReaderSetLineHeight(u16),
    ReaderSetMargin(u16),
    ReaderTogglePrintTypography,

    // Frontlight & Refresh Policy
    SetBrightness(u8),
    SetWarmth(u8),
    ApplyFrontlightPreset(u8, u8),
    SetRefreshPreset(RefreshPreset),
    SetFullRefreshCadence(u32),
    ManualCleanFlash,

    // Auth / Settings / Auxiliary
    RefreshQrCode,
    EnableOfflineDemo,
    SetNotesPage(usize),
    ToggleDarkMode,
    TogglePreference(&'static str),
    ImportLocalFiles,
    ClearToast,
    Quit,
}

/// Load the shared bundled Pinyin dictionary once across all instances.
pub fn bundled_pinyin_dictionary() -> &'static Dictionary {
    static DICT: OnceLock<Dictionary> = OnceLock::new();
    DICT.get_or_init(|| {
        let raw = std::str::from_utf8(kindle_fonts::cold_deferred_bytes!(
            "../../third_party/kindle-dev-kit/assets/pinyin/dictionary.tsv"
        ))
        .expect("bundled pinyin dictionary must be valid UTF-8");
        Dictionary::from_tsv(raw)
    })
}

/// Complete native `kindle-eink-ui` WeRead application state implementing [`EinkApp`].
pub struct WereadEinkApp {
    pub data_dir: PathBuf,
    pub store: Store,
    pub covers: CoverCache,
    pub preferences: AppPreferences,
    pub demo_mode: bool,
    pub offline: bool,

    pub screen: Screen,
    pub prev_screen_before_sleep: Screen,

    // Library state
    pub library_books: Vec<BookMetadata>,
    pub library_filter: LibraryFilter,
    pub library_sort: LibrarySort,
    pub library_page: usize,
    pub show_sort_popover: bool,

    // Bookstore / Search & IME state
    pub search_input: TextInputState,
    pub ime: ImeController<ImeTarget>,
    pub search_results: Vec<BookMetadata>,
    pub recent_queries: Vec<String>,
    pub search_page: usize,

    // Detail state
    pub detail_book: Option<Book>,
    pub detail_chapters: Vec<Chapter>,

    // Reader state
    pub reader: ReaderState,
    pub sans_measurer: Arc<dyn GlyphMeasurer + Send + Sync>,
    pub serif_measurer: Arc<dyn GlyphMeasurer + Send + Sync>,

    // Hardware control state
    pub frontlight: FrontlightControl,
    pub refresh_preset: RefreshPreset,
    pub full_refresh_every: u32,

    // Auth / QR state
    pub auth_qr_payload: String,
    pub auth_qr_image: Option<GrayImageRef>,
    pub auth_qr_generation: u64,
    pub auth_status: String,
    pub account_label: String,

    // Auxiliary state (Notes / Stats / Settings & Import)
    pub aux_tab: AuxTab,
    pub all_notes: Vec<NoteEntry>,
    pub notes_page: usize,
    pub stats_report: Report,
    pub storage_summary: StorageSummary,
    pub import_candidates: Vec<PathBuf>,

    // Font store metadata
    pub shared_store_root: PathBuf,
    pub font_source_label: String,
    pub font_fingerprint: u64,
    covers_opened: bool,

    // Transient UI state
    pub toast: Option<String>,
    pub theme_snapshot: ThemeMetrics,
}

impl WereadEinkApp {
    /// Initialize the full native application with `SharedAssetStore` font
    /// loading, SQLite `Store`, `CoverCache`, and initial screen setup.
    ///
    /// Returns `(WereadEinkApp, FontRegistry, ThemeMetrics)` ready to pass into
    /// `EinkRuntime::new(app, backend, theme).with_fonts(registry)`.
    pub fn open(config: EinkAppConfig, load_real_fonts: bool) -> Result<(Self, kindle_eink_ui::FontRegistry, ThemeMetrics)> {
        fs::create_dir_all(&config.data_dir)?;
        let db_name = if config.demo {
            "demo-library.sqlite"
        } else {
            "library.sqlite"
        };
        let store = Store::open(config.data_dir.join(db_name))?;
        if config.demo {
            demo::seed(&store)?;
        }

        let loaded_fonts: LoadedFonts = if load_real_fonts {
            load_shared_fonts(&config.data_dir)
        } else {
            LoadedFonts::fallback_only(&config.data_dir)
        };

        let mut preferences: AppPreferences = store
            .setting("preferences")?
            .unwrap_or_else(|| AppPreferences::for_device(config.profile.is_scribe()));
        if !config.profile.is_scribe() && preferences.reader.font_size == 24 {
            preferences.reader.font_size = 20;
        }
        preferences::sync_startup_dark_mode_hint(&config.data_dir, preferences.dark_mode);

        let theme = ThemeMetrics::for_profile(config.profile, preferences.dark_mode);
        let caps = LightCapabilities::from_profile(config.profile.name());
        let mut frontlight = FrontlightControl::new(caps);
        frontlight.set_brightness(10);
        if caps.warmth {
            frontlight.set_warmth(6);
        }

        // Defer CoverCache::open (second SQLite DB) and cover image decoding
        // until after Frame #1 paints so cold/warm startup skips cover I/O.
        let covers = CoverCache::empty();
        let account_label = SessionFile::new(&config.data_dir)
            .load()
            .ok()
            .flatten()
            .map(|sess| {
                if !sess.account_name.is_empty() {
                    format!("Signed in: {}", sess.account_name)
                } else if !sess.user_vid.is_empty() {
                    format!("Account VID: {}", sess.user_vid)
                } else {
                    "Configured local session".to_owned()
                }
            })
            .unwrap_or_else(|| {
                if config.demo {
                    "Demo Account (Offline)".to_owned()
                } else {
                    "Not signed in".to_owned()
                }
            });

        let mut reader = ReaderState::empty(config.profile.is_scribe());
        reader.font_family = if preferences.reader.font == "hei" {
            FontFamily::Sans
        } else {
            FontFamily::Serif
        };
        reader.font_size_px = (preferences.reader.font_size as u16).clamp(16, 38);
        reader.print_typography = preferences.reader.print_typography;

        let shared_store_root = loaded_fonts.shared_store_root.clone();
        let font_source_label = loaded_fonts.source_label();
        let font_fingerprint = loaded_fonts.font_fingerprint;
        let sans_measurer = Arc::clone(&loaded_fonts.sans_measurer);
        let serif_measurer = Arc::clone(&loaded_fonts.serif_measurer);
        let font_registry = loaded_fonts.registry;

        let mut app = Self {
            data_dir: config.data_dir,
            store,
            covers,
            preferences,
            demo_mode: config.demo,
            offline: config.offline,
            screen: Screen::Library,
            prev_screen_before_sleep: Screen::Library,
            library_books: Vec::new(),
            library_filter: LibraryFilter::All,
            library_sort: LibrarySort::Recent,
            library_page: 0,
            show_sort_popover: false,
            search_input: TextInputState::new("Search title or author (Pinyin / EN)")
                .with_policy(AdmissionPolicy::search_query(128, 64)),
            ime: ImeController::new(),
            search_results: Vec::new(),
            recent_queries: Vec::new(),
            search_page: 0,
            detail_book: None,
            detail_chapters: Vec::new(),
            reader,
            sans_measurer,
            serif_measurer,
            frontlight,
            refresh_preset: RefreshPreset::Normal,
            full_refresh_every: 6,
            auth_qr_payload: String::new(),
            auth_qr_image: None,
            auth_qr_generation: 1,
            auth_status: if config.offline {
                "Offline mode active. Connect Wi-Fi or continue in Offline Demo Mode.".to_owned()
            } else {
                "Waiting for QR scan confirmation...".to_owned()
            },
            account_label,
            aux_tab: AuxTab::Statistics,
            all_notes: Vec::new(),
            notes_page: 0,
            stats_report: Report::default(),
            storage_summary: StorageSummary::default(),
            import_candidates: Vec::new(),
            shared_store_root,
            font_source_label,
            font_fingerprint,
            covers_opened: false,
            toast: None,
            theme_snapshot: theme,
        };

        app.reload_library_startup();
        app.navigate_initial_screen(config.initial_screen, &theme);

        Ok((app, font_registry, theme))
    }

    pub fn dictionary(&self) -> &'static Dictionary {
        bundled_pinyin_dictionary()
    }

    pub fn refresh_policy_config(&self) -> RefreshPolicyConfig {
        RefreshPolicyConfig {
            preset: self.refresh_preset,
            reader_full_every: self.full_refresh_every,
            ..RefreshPolicyConfig::default()
        }
    }

    fn active_measurer(&self) -> Arc<dyn GlyphMeasurer + Send + Sync> {
        match self.reader.font_family {
            FontFamily::Sans => Arc::clone(&self.sans_measurer),
            FontFamily::Serif => Arc::clone(&self.serif_measurer),
        }
    }

    fn navigate_initial_screen(&mut self, initial: Screen, theme: &ThemeMetrics) {
        self.theme_snapshot = *theme;
        match initial {
            Screen::Library => {
                self.screen = Screen::Library;
            }
            Screen::Bookstore => {
                self.screen = Screen::Bookstore;
                self.run_search();
            }
            Screen::Detail => {
                if let Some(first_id) = self.first_readable_book_id() {
                    self.open_detail(&first_id);
                } else {
                    self.screen = Screen::Detail;
                }
            }
            Screen::Reader => {
                if let Some(first_id) = self.first_readable_book_id() {
                    self.open_reader(&first_id, None, theme);
                } else {
                    self.screen = Screen::Library;
                }
            }
            Screen::Auth => {
                if self.auth_qr_image.is_none() {
                    self.refresh_qr_payload();
                }
                self.screen = Screen::Auth;
            }
            Screen::Auxiliary => {
                self.reload_auxiliary_data();
                self.screen = Screen::Auxiliary;
            }
            Screen::SleepCover => {
                self.prev_screen_before_sleep = Screen::Library;
                self.screen = Screen::SleepCover;
            }
        }
    }

    pub fn first_readable_book_id(&self) -> Option<String> {
        self.library_books
            .iter()
            .find(|b| b.cached_chapters > 0 || b.total_chapters > 0)
            .or_else(|| self.library_books.first())
            .map(|b| b.id.clone())
    }

    /// Startup Frame #1 path: read book metadata only without opening the
    /// cover SQLite cache or decoding covers for the entire library.
    pub fn reload_library_startup(&mut self) {
        self.library_books = self.store.book_metadata().unwrap_or_default();
        self.search_results = self.library_books.clone();
    }

    /// Lazily open `CoverCache` and warm only the currently visible shelf page.
    pub fn warm_visible_covers(&mut self) -> usize {
        if !self.covers_opened {
            self.covers = CoverCache::open(&self.data_dir);
            self.covers_opened = true;
        }
        let page_size = if self.theme_snapshot.profile.is_scribe() {
            8
        } else {
            6
        };
        let start = self.library_page * page_size;
        let targets: Vec<(String, String)> = self
            .filtered_library_books()
            .into_iter()
            .skip(start)
            .take(page_size)
            .map(|b| (b.id.clone(), b.cover_url.clone()))
            .collect();
        let mut loaded = 0usize;
        for (id, url) in targets {
            if self.covers.get_loaded(&id).is_none() && self.covers.load_or_get(&id, &url).is_some()
            {
                loaded += 1;
            }
        }
        loaded
    }

    pub fn reload_library(&mut self) {
        self.library_books = self.store.book_metadata().unwrap_or_default();
        self.recent_queries = self.store.recent_queries(6).unwrap_or_default();
        self.search_results = self.library_books.clone();
        let _ = self.warm_visible_covers();
    }

    pub fn filtered_library_books(&self) -> Vec<&BookMetadata> {
        let mut items: Vec<&BookMetadata> = self
            .library_books
            .iter()
            .filter(|b| b.on_shelf && !b.id.starts_with("article:"))
            .filter(|b| match self.library_filter {
                LibraryFilter::All => true,
                LibraryFilter::Reading => b.progress > 0.001 && !b.finished,
                LibraryFilter::Unread => b.progress <= 0.001 && !b.finished,
                LibraryFilter::Local => b.source == "local" || b.source == "demo",
            })
            .collect();

        match self.library_sort {
            LibrarySort::Recent => {}
            LibrarySort::Title => items.sort_by(|a, b| a.title.cmp(&b.title)),
            LibrarySort::Progress => items.sort_by(|a, b| {
                b.progress
                    .partial_cmp(&a.progress)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
        }
        items
    }

    pub fn run_search(&mut self) {
        let query = self.search_input.text().trim().to_owned();
        if query.is_empty() {
            self.search_results = self
                .library_books
                .iter()
                .filter(|b| !b.id.starts_with("article:"))
                .cloned()
                .collect();
        } else {
            let _ = self.store.remember_query(&query);
            self.recent_queries = self.store.recent_queries(6).unwrap_or_default();
            self.search_results = self
                .store
                .search_book_metadata(&query, false)
                .unwrap_or_default()
                .into_iter()
                .filter(|b| !b.id.starts_with("article:"))
                .collect();
        }
        self.search_page = 0;
    }

    pub fn open_detail(&mut self, book_id: &str) {
        self.detail_book = self.store.book(book_id).ok().flatten();
        if let Some(ref b) = self.detail_book {
            let _ = self.covers.load_or_get(&b.id, &b.cover_url);
        }
        self.detail_chapters = self.store.chapter_metadata(book_id).unwrap_or_default();
        self.screen = Screen::Detail;
        self.show_sort_popover = false;
    }

    pub fn open_reader(
        &mut self,
        book_id: &str,
        chapter_override: Option<u32>,
        theme: &ThemeMetrics,
    ) {
        self.theme_snapshot = *theme;
        let book = self.store.book(book_id).ok().flatten();
        let chapters = self.store.chapter_metadata(book_id).unwrap_or_default();
        let saved_pos = self.store.position(book_id).ok().flatten();

        let target_chapter = chapter_override
            .or_else(|| saved_pos.as_ref().map(|p| p.chapter_index))
            .unwrap_or(0);
        let target_char = if chapter_override.is_some() {
            0
        } else {
            saved_pos.as_ref().map_or(0, |p| p.char_offset)
        };

        self.reader.book_id = book_id.to_owned();
        self.reader.book_title = book
            .as_ref()
            .map_or_else(|| book_id.to_owned(), |b| b.title.clone());
        self.reader.book_author = book.as_ref().map_or_else(String::new, |b| b.author.clone());
        self.reader.chapters = chapters;
        self.reader.bookmarks = load_bounded_bookmarks(&self.store, book_id, 64);
        self.reader.annotations = load_bounded_annotations(&self.store, book_id, 64);
        self.reader.chrome_visible = false;
        self.reader.sub_panel = ReaderSubPanel::None;
        self.reader.toc_page = 0;
        self.reader.notes_page = 0;

        self.load_reader_chapter(target_chapter, target_char, theme);
        self.screen = Screen::Reader;
        self.show_sort_popover = false;
    }

    fn load_reader_chapter(&mut self, chapter_index: u32, char_offset: u32, theme: &ThemeMetrics) {
        let clamped_idx = if self.reader.chapters.is_empty() {
            chapter_index
        } else {
            chapter_index.min(self.reader.chapters.len().saturating_sub(1) as u32)
        };

        let chapter_title = self
            .reader
            .chapters
            .iter()
            .find(|c| c.index == clamped_idx)
            .map(|c| c.title.clone())
            .or_else(|| {
                self.store
                    .chapter_title(&self.reader.book_id, clamped_idx)
                    .ok()
                    .flatten()
            })
            .unwrap_or_else(|| format!("Chapter {}", clamped_idx + 1));

        let body = self
            .store
            .chapter_body(&self.reader.book_id, clamped_idx)
            .ok()
            .flatten()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| {
                format!(
                    "{}\n\nNo cached body text is stored locally for this chapter yet.",
                    chapter_title
                )
            });

        self.reader.chapter_index = clamped_idx;
        self.reader.chapter_title = chapter_title;
        self.reader.source = Arc::from(body);
        let target_byte = self.reader.byte_offset_for_char(char_offset);
        let measurer = self.active_measurer();
        self.reader.repaginate(theme, measurer, Some(target_byte));
        self.persist_reader_position();
    }

    fn persist_reader_position(&self) {
        if self.reader.book_id.is_empty() {
            return;
        }
        let pos = ReadingPosition {
            book_id: self.reader.book_id.clone(),
            chapter_index: self.reader.chapter_index,
            char_offset: self.reader.current_char_offset(),
            updated_at: Utc::now().timestamp(),
            device: "kindle-eink".to_owned(),
        };
        let progress = self.reader.progress_ratio();
        let finished = progress >= 0.995;
        let _ = self
            .store
            .save_position_and_progress(&pos, progress, finished);
    }

    fn step_reader_page(&mut self, forward: bool, theme: &ThemeMetrics) -> bool {
        if forward {
            if self.reader.page_index + 1 < self.reader.page_count() {
                self.reader.page_index += 1;
                self.persist_reader_position();
                return true;
            }
            let next_chapter = self.reader.chapter_index + 1;
            if (next_chapter as usize) < self.reader.chapters.len() {
                self.load_reader_chapter(next_chapter, 0, theme);
                return true;
            }
            false
        } else {
            if self.reader.page_index > 0 {
                self.reader.page_index -= 1;
                self.persist_reader_position();
                return true;
            }
            if self.reader.chapter_index > 0 {
                let prev_chapter = self.reader.chapter_index - 1;
                self.load_reader_chapter(prev_chapter, u32::MAX, theme);
                self.reader.page_index = self.reader.page_count().saturating_sub(1);
                self.persist_reader_position();
                return true;
            }
            false
        }
    }

    fn toggle_current_bookmark(&mut self) {
        if self.reader.book_id.is_empty() {
            return;
        }
        let cur_char = self.reader.current_char_offset();
        let existing_id = self
            .reader
            .bookmarks
            .iter()
            .find(|bm| {
                bm.chapter_index == self.reader.chapter_index
                    && bm.char_offset.abs_diff(cur_char) < 256
            })
            .map(|bm| bm.id.clone());

        if let Some(id) = existing_id {
            let _ = self.store.delete_bookmark(&id);
            self.toast = Some("Bookmark removed".to_owned());
        } else {
            let bm = Bookmark {
                id: format!(
                    "bm-{}-{}-{}",
                    self.reader.book_id, self.reader.chapter_index, cur_char
                ),
                book_id: self.reader.book_id.clone(),
                chapter_index: self.reader.chapter_index,
                char_offset: cur_char,
                label: format!(
                    "{} (p.{})",
                    self.reader.chapter_title,
                    self.reader.page_index + 1
                ),
                created_at: Utc::now().timestamp(),
            };
            let _ = self.store.save_bookmark(&bm);
            self.toast = Some("Bookmark saved".to_owned());
        }
        self.reader.bookmarks = load_bounded_bookmarks(&self.store, &self.reader.book_id, 64);
    }

    pub fn refresh_qr_payload(&mut self) {
        self.auth_qr_generation = self.auth_qr_generation.saturating_add(1);
        let token = format!(
            "kindle-eink-{:x}",
            self.auth_qr_generation
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        );
        self.auth_qr_payload = format!("https://weread.qq.com/web/confirm?uid={token}");
        self.auth_qr_image = build_qr_image(&self.auth_qr_payload, 6, self.auth_qr_generation);
    }

    pub fn reload_auxiliary_data(&mut self) {
        let books = self.store.books().unwrap_or_default();
        let sessions = self
            .store
            .sessions(0, Utc::now().timestamp() + 86_400)
            .unwrap_or_default();

        let mut all_annotations = Vec::new();
        let mut all_notes = Vec::new();

        for book in &books {
            if book.id.starts_with("article:") {
                continue;
            }
            for ann in load_bounded_annotations(&self.store, &book.id, 64) {
                all_notes.push(NoteEntry {
                    book_id: book.id.clone(),
                    book_title: book.title.clone(),
                    chapter_index: ann.chapter_index,
                    location: format!("Ch. {} note", ann.chapter_index + 1),
                    excerpt: if ann.note.is_empty() {
                        ann.quote.clone()
                    } else {
                        ann.note.clone()
                    },
                });
                all_annotations.push(ann);
            }
            for bm in load_bounded_bookmarks(&self.store, &book.id, 64) {
                all_notes.push(NoteEntry {
                    book_id: book.id.clone(),
                    book_title: book.title.clone(),
                    chapter_index: bm.chapter_index,
                    location: format!("Ch. {} bookmark", bm.chapter_index + 1),
                    excerpt: if bm.label.is_empty() {
                        format!("Offset {}", bm.char_offset)
                    } else {
                        bm.label
                    },
                });
            }
        }

        self.all_notes = all_notes;
        self.stats_report =
            statistics::summarize("week", 0, Utc::now(), &sessions, &books, &all_annotations);
        self.storage_summary = self.store.summary().unwrap_or_default();
        self.import_candidates = scan_import_candidates(&self.data_dir.join("imports"));
    }

    pub fn import_local_files(&mut self) -> usize {
        let candidates = scan_import_candidates(&self.data_dir.join("imports"));
        let mut imported_count = 0usize;
        for path in candidates {
            if let Ok(imported) = importer::import_file(&path) {
                if self.store.upsert_book(&imported.book).is_ok() {
                    let _ = self
                        .store
                        .replace_catalog(&imported.book.id, &imported.chapters);
                    imported_count += 1;
                }
            }
        }
        self.reload_library();
        self.reload_auxiliary_data();
        imported_count
    }

    fn save_preferences(&self) {
        let _ = self.store.set_setting("preferences", &self.preferences);
        preferences::sync_startup_dark_mode_hint(&self.data_dir, self.preferences.dark_mode);
    }

    /// Enter sleep cover mode directly (used by `EventLoopCore::with_sleep_cover_hook`).
    pub fn enter_sleep_cover(&mut self) {
        if self.screen != Screen::SleepCover {
            self.prev_screen_before_sleep = self.screen;
            self.screen = Screen::SleepCover;
        }
    }

    /// Leave sleep cover mode and restore the previous active screen.
    pub fn exit_sleep_cover(&mut self) {
        if self.screen == Screen::SleepCover {
            self.screen = self.prev_screen_before_sleep;
        }
    }
}

fn load_bounded_annotations(store: &Store, book_id: &str, max_rows: usize) -> Vec<Annotation> {
    let Ok(page) = store.annotation_headers_page(book_id, 0, max_rows) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for chunk in page.headers.chunks(16) {
        let keys: Vec<_> = chunk.iter().map(|h| h.key.clone()).collect();
        if let Ok(records) = store.annotation_records(book_id, &keys) {
            out.extend(records);
        }
    }
    out
}

fn load_bounded_bookmarks(store: &Store, book_id: &str, max_rows: usize) -> Vec<Bookmark> {
    let Ok(page) = store.bookmark_geometry_page(book_id, 0, max_rows) else {
        return Vec::new();
    };
    let mut headers = Vec::new();
    for geom in &page.geometries {
        if let Ok(Some(hdr)) = store.bookmark_header_for_geometry(book_id, geom) {
            headers.push(hdr);
        }
    }
    let mut out = Vec::new();
    for chunk in headers.chunks(16) {
        if let Ok(records) = store.bookmark_records(book_id, chunk) {
            out.extend(records);
        }
    }
    out
}

fn scan_import_candidates(imports_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(imports_dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("epub") || ext.eq_ignore_ascii_case("txt")
                    })
        })
        .collect();
    files.sort();
    files
}

impl EinkApp for WereadEinkApp {
    type Action = Action;

    fn update(&mut self, action: Action, ctx: &mut AppContext<Action>) {
        let theme = *ctx.theme();
        self.theme_snapshot = theme;
        self.toast = None;

        match action {
            Action::SelectNavTab(tab) => {
                self.show_sort_popover = false;
                self.ime.close();
                self.search_input.set_focused(false);
                match tab {
                    NavTab::Library => {
                        self.reload_library();
                        self.screen = Screen::Library;
                    }
                    NavTab::Bookstore => {
                        self.screen = Screen::Bookstore;
                        self.run_search();
                    }
                    NavTab::Notes => {
                        self.aux_tab = AuxTab::Notes;
                        self.reload_auxiliary_data();
                        self.screen = Screen::Auxiliary;
                    }
                    NavTab::Profile => {
                        if self.aux_tab == AuxTab::Notes {
                            self.aux_tab = AuxTab::Statistics;
                        }
                        self.reload_auxiliary_data();
                        self.screen = Screen::Auxiliary;
                    }
                }
                ctx.request_refresh(if self.preferences.flash_on_navigation {
                    RefreshIntent::UiNormal
                } else {
                    RefreshIntent::Auto
                });
            }
            Action::BackToLibrary => {
                self.show_sort_popover = false;
                self.ime.close();
                self.search_input.set_focused(false);
                self.reader.chrome_visible = false;
                self.reader.sub_panel = ReaderSubPanel::None;
                self.reload_library();
                self.screen = Screen::Library;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::OpenBookDetail(book_id) => {
                self.open_detail(&book_id);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::OpenReaderForBook {
                book_id,
                chapter_index,
            } => {
                self.open_reader(&book_id, chapter_index, &theme);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::OpenAuth => {
                self.show_sort_popover = false;
                if self.auth_qr_image.is_none() {
                    self.refresh_qr_payload();
                }
                self.screen = Screen::Auth;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SelectAuxTab(tab) => {
                self.aux_tab = tab;
                self.reload_auxiliary_data();
                self.screen = Screen::Auxiliary;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::WarmStartupDeferred => {
                if self.recent_queries.is_empty() {
                    self.recent_queries = self.store.recent_queries(6).unwrap_or_default();
                }
                if self.warm_visible_covers() > 0 {
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::EnterSleepCover => {
                self.show_sort_popover = false;
                self.enter_sleep_cover();
                ctx.request_refresh(RefreshIntent::CleanFlash);
            }
            Action::ExitSleepCover => {
                self.exit_sleep_cover();
                ctx.request_refresh(RefreshIntent::CleanFlash);
            }
            Action::SetLibraryFilter(filter) => {
                self.library_filter = filter;
                self.library_page = 0;
                self.show_sort_popover = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetLibrarySort(sort) => {
                self.library_sort = sort;
                self.library_page = 0;
                self.show_sort_popover = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ToggleSortPopover => {
                self.show_sort_popover = !self.show_sort_popover;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetLibraryPage(page) => {
                self.library_page = page;
                self.show_sort_popover = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::FocusSearchInput => {
                self.search_input
                    .open_ime(&mut self.ime, ImeTarget::Search, "Search Books", false);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ClearSearchInput => {
                self.search_input.clear();
                self.ime.input.clear();
                self.run_search();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ApplyRecentQuery(query) => {
                let _ = self.search_input.set_text(&query);
                self.ime.close();
                self.search_input.set_focused(false);
                self.run_search();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ExecuteSearch => {
                self.ime.close();
                self.search_input.set_focused(false);
                self.run_search();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetSearchPage(page) => {
                self.search_page = page;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::Keyboard(kb_action) => {
                let dict = bundled_pinyin_dictionary();
                match self
                    .search_input
                    .apply_ime_action(&mut self.ime, dict, &kb_action)
                {
                    KeyboardOutcome::Changed => {
                        self.run_search();
                    }
                    KeyboardOutcome::Submitted(_, _) => {
                        self.run_search();
                    }
                    KeyboardOutcome::Closed => {}
                    KeyboardOutcome::Rejected => {
                        self.toast = Some("Input limit reached".to_owned());
                    }
                    KeyboardOutcome::Ignored => {}
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ToggleDetailShelf => {
                if let Some(ref mut book) = self.detail_book {
                    book.on_shelf = !book.on_shelf;
                    let _ = self.store.set_on_shelf(&book.id, book.on_shelf);
                    self.toast = Some(if book.on_shelf {
                        "Added to shelf".to_owned()
                    } else {
                        "Removed from shelf".to_owned()
                    });
                    self.reload_library();
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderNextPage { swipe } => {
                self.reader.chrome_visible = false;
                self.reader.sub_panel = ReaderSubPanel::None;
                if self.step_reader_page(true, &theme) {
                    ctx.request_refresh(RefreshIntent::PageTurn { swipe });
                } else {
                    self.toast = Some("Reached end of book".to_owned());
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::ReaderPrevPage { swipe } => {
                self.reader.chrome_visible = false;
                self.reader.sub_panel = ReaderSubPanel::None;
                if self.step_reader_page(false, &theme) {
                    ctx.request_refresh(RefreshIntent::PageTurn { swipe });
                } else {
                    self.toast = Some("At beginning of book".to_owned());
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::ReaderToggleChrome => {
                if self.reader.sub_panel != ReaderSubPanel::None {
                    self.reader.sub_panel = ReaderSubPanel::None;
                } else {
                    self.reader.chrome_visible = !self.reader.chrome_visible;
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderSetSubPanel(panel) => {
                if self.reader.sub_panel == panel && panel != ReaderSubPanel::None {
                    self.reader.sub_panel = ReaderSubPanel::None;
                } else {
                    self.reader.sub_panel = panel;
                    if panel != ReaderSubPanel::None {
                        self.reader.chrome_visible = true;
                    }
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderTocPage(page) => {
                self.reader.toc_page = page;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderNotesPage(page) => {
                self.reader.notes_page = page;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderJumpChapter(chapter_index) => {
                self.reader.sub_panel = ReaderSubPanel::None;
                self.reader.chrome_visible = false;
                self.load_reader_chapter(chapter_index, 0, &theme);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderJumpPosition {
                chapter_index,
                char_offset,
            } => {
                self.reader.sub_panel = ReaderSubPanel::None;
                self.reader.chrome_visible = false;
                self.load_reader_chapter(chapter_index, char_offset, &theme);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderToggleBookmark => {
                self.toggle_current_bookmark();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderSetFontFamily(family) => {
                self.reader.font_family = family;
                self.preferences.reader.font = match family {
                    FontFamily::Sans => "hei".to_owned(),
                    FontFamily::Serif => "song".to_owned(),
                };
                self.save_preferences();
                let measurer = self.active_measurer();
                self.reader.repaginate(&theme, measurer, None);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderSetFontSize(px) => {
                self.reader.font_size_px = px.clamp(16, 38);
                self.preferences.reader.font_size = u32::from(self.reader.font_size_px);
                self.save_preferences();
                let measurer = self.active_measurer();
                self.reader.repaginate(&theme, measurer, None);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderSetLineHeight(tenths) => {
                self.reader.line_height_tenths = tenths.clamp(13, 22);
                let measurer = self.active_measurer();
                self.reader.repaginate(&theme, measurer, None);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderSetMargin(margin) => {
                self.reader.horiz_margin_px = margin.clamp(16, 64);
                let measurer = self.active_measurer();
                self.reader.repaginate(&theme, measurer, None);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderTogglePrintTypography => {
                self.reader.print_typography = !self.reader.print_typography;
                self.preferences.reader.print_typography = self.reader.print_typography;
                self.save_preferences();
                let measurer = self.active_measurer();
                self.reader.repaginate(&theme, measurer, None);
                self.persist_reader_position();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetBrightness(level) => {
                self.frontlight.set_brightness(level);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetWarmth(level) => {
                self.frontlight.set_warmth(level);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ApplyFrontlightPreset(b, w) => {
                self.frontlight.set_brightness(b);
                self.frontlight.set_warmth(w);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetRefreshPreset(preset) => {
                self.refresh_preset = preset;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetFullRefreshCadence(cadence) => {
                self.full_refresh_every = cadence.min(20);
                self.preferences.reader.refresh_interval = self.full_refresh_every;
                self.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ManualCleanFlash => {
                ctx.request_refresh(RefreshIntent::CleanFlash);
            }
            Action::RefreshQrCode => {
                self.refresh_qr_payload();
                self.auth_status = "QR code refreshed. Scan with WeChat / WeRead.".to_owned();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::EnableOfflineDemo => {
                self.demo_mode = true;
                let _ = demo::seed(&self.store);
                self.account_label = "Demo Account (Offline)".to_owned();
                self.reload_library();
                self.reload_auxiliary_data();
                self.screen = Screen::Library;
                self.toast = Some("Offline demo catalog loaded".to_owned());
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetNotesPage(page) => {
                self.notes_page = page;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ToggleDarkMode => {
                self.preferences.dark_mode = !self.preferences.dark_mode;
                self.save_preferences();
                self.toast = Some(if self.preferences.dark_mode {
                    "Dark mode enabled".to_owned()
                } else {
                    "Light mode enabled".to_owned()
                });
                ctx.request_refresh(RefreshIntent::CleanFlash);
            }
            Action::TogglePreference(key) => {
                if self.preferences.apply_toggle(key) {
                    self.save_preferences();
                    if self.reader.print_typography != self.preferences.reader.print_typography {
                        self.reader.print_typography = self.preferences.reader.print_typography;
                        if !self.reader.source.is_empty() {
                            let measurer = self.active_measurer();
                            self.reader.repaginate(&theme, measurer, None);
                            self.persist_reader_position();
                        }
                    }
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ImportLocalFiles => {
                let count = self.import_local_files();
                self.toast = Some(if count > 0 {
                    format!("Imported {count} local book(s)")
                } else {
                    "No importable EPUB/TXT files found".to_owned()
                });
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ClearToast => {
                self.toast = None;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::Quit => {
                ctx.quit();
            }
        }
    }

    fn view(&self, ui: &mut Ui<'_, Action>) {
        match self.screen {
            Screen::Library => screens::render_library_screen(ui, self),
            Screen::Bookstore => screens::render_bookstore_screen(ui, self),
            Screen::Detail => screens::render_detail_screen(ui, self),
            Screen::Reader => render_reader_screen(
                ui,
                &self.reader,
                self.preferences.dark_mode,
                self.frontlight.brightness(),
                self.frontlight.warmth(),
                self.frontlight.capabilities().warmth,
                self.refresh_preset,
                self.full_refresh_every,
                self.toast.as_deref(),
            ),
            Screen::Auth => screens::render_auth_screen(ui, self),
            Screen::Auxiliary => screens::render_auxiliary_screen(ui, self),
            Screen::SleepCover => screens::render_sleep_cover_screen(ui, self),
        }
    }

    fn on_gesture(&mut self, gesture: Gesture, ctx: &mut AppContext<Action>) {
        let theme = *ctx.theme();
        match self.screen {
            Screen::Library if self.show_sort_popover => {
                if matches!(gesture, Gesture::Tap { .. }) {
                    self.show_sort_popover = false;
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Screen::SleepCover => {
                if matches!(gesture, Gesture::Tap { .. }) {
                    ctx.dispatch(Action::ExitSleepCover);
                }
            }
            Screen::Reader => match gesture {
                Gesture::Swipe { direction, .. } => match direction {
                    SwipeDirection::Left => {
                        ctx.dispatch(Action::ReaderNextPage {
                            swipe: Some(SwipeDirection::Left),
                        });
                    }
                    SwipeDirection::Right => {
                        ctx.dispatch(Action::ReaderPrevPage {
                            swipe: Some(SwipeDirection::Right),
                        });
                    }
                    SwipeDirection::Up | SwipeDirection::Down => {}
                },
                Gesture::Tap { x, .. } => {
                    if self.reader.chrome_visible {
                        ctx.dispatch(Action::ReaderToggleChrome);
                    } else {
                        let width = theme.logical_width.max(1) as i32;
                        if x < (width * 3) / 10 {
                            ctx.dispatch(Action::ReaderPrevPage { swipe: None });
                        } else if x > (width * 7) / 10 {
                            ctx.dispatch(Action::ReaderNextPage { swipe: None });
                        } else {
                            ctx.dispatch(Action::ReaderToggleChrome);
                        }
                    }
                }
                Gesture::LongPress { .. } => {
                    ctx.dispatch(Action::ReaderToggleBookmark);
                }
            },
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use kindle_eink_ui::{
        AdmissionRejectReason, DisplayBackend, EinkRuntime, EventLoopCore, HeadlessBackend,
        LifecyclePhase, TouchEvent,
    };
    use kindle_hw::orientation::NativePortraitOrientation;
    use kindle_hw::supervisor_protocol::{LaunchMode, SnapshotEpdc, SnapshotPortrait};
    use kindle_hw::supervisor_sock::{IpcMessage, IpcMsgType, RecvOutcome, SupervisorSockEndpoint};

    use super::*;

    fn make_runtime(
        profile: DeviceProfile,
        load_real_fonts: bool,
    ) -> (tempfile::TempDir, EinkRuntime<WereadEinkApp, HeadlessBackend>) {
        let dir = tempfile::tempdir().unwrap();
        let cfg = EinkAppConfig {
            data_dir: dir.path().to_path_buf(),
            profile,
            demo: true,
            offline: true,
            initial_screen: Screen::Library,
        };
        let (app, fonts, theme) = WereadEinkApp::open(cfg, load_real_fonts).unwrap();
        let backend = match profile {
            DeviceProfile::Scribe => HeadlessBackend::new_ksc(),
            _ => HeadlessBackend::new_kpw6(),
        };
        let rt = EinkRuntime::new(app, backend, theme).with_fonts(fonts);
        (dir, rt)
    }

    #[test]
    fn shared_asset_store_loads_startup_font_via_mmap_and_skrifa() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = load_shared_fonts(dir.path());
        assert!(loaded.sans_path.is_some(), "expected StartupSansSC to install via SharedAssetStore");
        let path = loaded.sans_path.as_ref().unwrap();
        assert!(path.is_file());
        // Verify SkrifaFace measures both ASCII and CJK glyphs with positive advances.
        assert!(loaded.sans_measurer.advance('A', 22.0) > 0.0);
        assert!(loaded.sans_measurer.advance('书', 22.0) > 0.0);
    }

    #[test]
    fn dual_device_all_seven_screens_pass_touch_target_and_du_binary_audits() {
        for profile in [DeviceProfile::Scribe, DeviceProfile::Paperwhite6] {
            let (dir, mut rt) = make_runtime(profile, false);

            // 1. Library screen (KSC 4-col / KPW6 3-col).
            let p0 = rt.render_frame(RefreshIntent::Auto).unwrap();
            assert!(p0.flashing);
            rt.backend().assert_min_touch_targets(rt.arena());

            // Exercise filter chips + sort popover.
            let _ = rt
                .dispatch(Action::SetLibraryFilter(LibraryFilter::Reading))
                .unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());
            let _ = rt.dispatch(Action::ToggleSortPopover).unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());
            let _ = rt
                .dispatch(Action::SetLibrarySort(LibrarySort::Title))
                .unwrap();
            let _ = rt
                .dispatch(Action::SetLibraryFilter(LibraryFilter::All))
                .unwrap();

            // 2. Bookstore / Search + Pinyin IME ("nihao" -> pick candidate -> submit).
            let _ = rt
                .dispatch(Action::SelectNavTab(NavTab::Bookstore))
                .unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());
            let _ = rt.dispatch(Action::FocusSearchInput).unwrap();
            assert!(rt.app().ime.is_open());
            rt.backend().assert_min_touch_targets(rt.arena());

            for ch in "shu".chars() {
                let _ = rt
                    .dispatch(Action::Keyboard(KeyboardAction::Char(ch)))
                    .unwrap();
            }
            let cands = rt.app().ime.candidates(rt.app().dictionary());
            assert!(
                !cands.is_empty(),
                "expected Pinyin IME candidates for 'shu'"
            );
            let chosen = cands[0].clone();
            let _ = rt
                .dispatch(Action::Keyboard(KeyboardAction::PickCandidate(chosen.clone())))
                .unwrap();
            assert_eq!(rt.app().search_input.text(), chosen);
            let _ = rt.dispatch(Action::Keyboard(KeyboardAction::Submit)).unwrap();
            assert!(!rt.app().ime.is_open());
            rt.backend().assert_min_touch_targets(rt.arena());

            // 3. Book Detail screen for demo-0.
            let _ = rt
                .dispatch(Action::OpenBookDetail("demo-0".to_owned()))
                .unwrap();
            assert_eq!(rt.app().screen, Screen::Detail);
            assert!(rt.app().detail_book.is_some());
            assert!(!rt.app().detail_chapters.is_empty());
            rt.backend().assert_min_touch_targets(rt.arena());

            // 4. Reader screen + sub-panels (TOC, Typography, Frontlight, Refresh, Notes).
            let _ = rt
                .dispatch(Action::OpenReaderForBook {
                    book_id: "demo-0".to_owned(),
                    chapter_index: Some(0),
                })
                .unwrap();
            assert_eq!(rt.app().screen, Screen::Reader);
            assert!(rt.app().reader.page_count() >= 1);

            // Toggle TOC, Typography, Frontlight, RefreshPolicy, Notes.
            for panel in [
                ReaderSubPanel::Toc,
                ReaderSubPanel::Typography,
                ReaderSubPanel::Frontlight,
                ReaderSubPanel::RefreshPolicy,
                ReaderSubPanel::Notes,
            ] {
                let _ = rt.dispatch(Action::ReaderSetSubPanel(panel)).unwrap();
                rt.backend().assert_min_touch_targets(rt.arena());
            }
            // Typography font size adjustment triggers repagination cleanly.
            let _ = rt.dispatch(Action::ReaderSetFontSize(28)).unwrap();
            assert_eq!(rt.app().reader.font_size_px, 28);
            let _ = rt.dispatch(Action::ReaderToggleBookmark).unwrap();
            assert!(!rt.app().reader.bookmarks.is_empty());
            let _ = rt
                .dispatch(Action::ReaderSetSubPanel(ReaderSubPanel::None))
                .unwrap();

            // 5. Auth QR screen.
            let _ = rt.dispatch(Action::OpenAuth).unwrap();
            assert_eq!(rt.app().screen, Screen::Auth);
            assert!(rt.app().auth_qr_image.is_some());
            rt.backend().assert_min_touch_targets(rt.arena());

            // 6. Auxiliary screens: Notes, Statistics, Settings + real local TXT import.
            let imports_dir = dir.path().join("imports");
            fs::create_dir_all(&imports_dir).unwrap();
            fs::write(
                imports_dir.join("local-sample.txt"),
                "Chapter 1\n\nA local plain text sample imported into WeRead.\n",
            )
            .unwrap();

            for tab in [AuxTab::Notes, AuxTab::Statistics, AuxTab::Settings] {
                let _ = rt.dispatch(Action::SelectAuxTab(tab)).unwrap();
                rt.backend().assert_min_touch_targets(rt.arena());
            }
            assert!(rt.app().stats_report.seconds > 0);
            assert_eq!(rt.app().import_candidates.len(), 1);
            let _ = rt.dispatch(Action::ImportLocalFiles).unwrap();
            assert!(
                rt.app()
                    .library_books
                    .iter()
                    .any(|b| b.source == "local")
            );

            // 7. Sleep Cover screen.
            let _ = rt.dispatch(Action::EnterSleepCover).unwrap();
            assert_eq!(rt.app().screen, Screen::SleepCover);

            // Strict DU binary invariant across the entire multi-screen session!
            rt.backend().assert_du_updates_strictly_binary();
        }
    }

    #[test]
    fn reader_chrome_toggle_keeps_dirty_ratio_under_25pct_and_restores_exact_pixels() {
        for profile in [DeviceProfile::Scribe, DeviceProfile::Paperwhite6] {
            let (_dir, mut rt) = make_runtime(profile, false);
            let _ = rt.render_frame(RefreshIntent::Auto).unwrap();

            // Open reader on demo-0 chapter 0.
            let _ = rt
                .dispatch(Action::OpenReaderForBook {
                    book_id: "demo-0".to_owned(),
                    chapter_index: Some(0),
                })
                .unwrap();
            assert!(!rt.app().reader.chrome_visible);

            let baseline_pixels = rt.backend().pixels().to_vec();
            let (phys_w, phys_h) = rt.backend().geometry().canvas_size();

            // Toggle chrome ON: header + toolbar only (< 25% dirty area).
            let open_plan = rt.dispatch(Action::ReaderToggleChrome).unwrap();
            assert!(rt.app().reader.chrome_visible);
            assert_eq!(
                open_plan.rect_count, 2,
                "expected 2 disjoint damage bands (top header & bottom toolbar) on {profile:?}"
            );
            let open_frame_idx = rt.backend().history().len() - 1;
            rt.backend().assert_dirty_ratio_below(open_frame_idx, 0.25);
            rt.backend().assert_min_touch_targets(rt.arena());

            // Center text pixels MUST remain bit-for-bit untouched!
            let center_y = (phys_h / 2) as usize;
            for x in (64..(phys_w as usize - 64)).step_by(29) {
                let idx = center_y * (phys_w as usize) + x;
                assert_eq!(
                    rt.backend().pixels()[idx],
                    baseline_pixels[idx],
                    "center reader pixel altered on {profile:?}"
                );
            }

            // Toggle chrome OFF: restores top & bottom bands bit-for-bit!
            // Per-region EPDC waveform scheduling may split distinct SurfaceClasses
            // (e.g., Binary paper margins vs. GrayText lines) into up to MAX_DAMAGE_RECTS
            // disjoint regions while keeping total dirty area well below 25%.
            let close_plan = rt.dispatch(Action::ReaderToggleChrome).unwrap();
            assert!(!rt.app().reader.chrome_visible);
            assert!(
                (2..=kindle_eink_ui::MAX_DAMAGE_RECTS).contains(&close_plan.rect_count),
                "expected 2..={} disjoint damage regions on chrome close for {profile:?}, got {}",
                kindle_eink_ui::MAX_DAMAGE_RECTS,
                close_plan.rect_count
            );
            let close_frame_idx = rt.backend().history().len() - 1;
            rt.backend().assert_dirty_ratio_below(close_frame_idx, 0.25);
            assert_eq!(
                rt.backend().pixels(),
                baseline_pixels.as_slice(),
                "closing reader chrome must restore exact reader pixels on {profile:?}"
            );

            rt.backend().assert_du_updates_strictly_binary();
        }
    }

    #[test]
    fn text_input_admission_policy_rejects_oversized_and_multiline_queries() {
        let mut input = TextInputState::new("Search")
            .with_policy(AdmissionPolicy::search_query(12, 8));
        assert_eq!(input.insert_str("微信读书"), Ok(true));
        assert_eq!(input.byte_len(), 12);
        assert_eq!(input.scalar_len(), 4);
        assert!(matches!(
            input.insert_char('!'),
            Err(AdmissionRejectReason::ExceedsByteLimit { .. })
        ));
        assert_eq!(input.text(), "微信读书");
        assert!(matches!(
            input.set_text("line1\nline2"),
            Err(AdmissionRejectReason::DisallowedChar('\n'))
        ));
    }

    #[test]
    fn supervisor_sleep_req_presents_sleep_cover_and_wake_req_restores_screen() {
        let (_dir, rt) = make_runtime(DeviceProfile::Scribe, false);
        let (sup, app_sock) = SupervisorSockEndpoint::pair().unwrap();

        let mut core = EventLoopCore::new(rt)
            .unwrap()
            .with_sleep_cover_hook(|runtime, allow_cover| {
                if allow_cover && runtime.app().preferences.sleep_cover {
                    runtime.app_mut().enter_sleep_cover();
                    let _ = runtime.render_frame(RefreshIntent::CleanFlash)?;
                    Ok(true)
                } else {
                    Ok(false)
                }
            });
        core.render_initial_frame().unwrap();

        // HelloSnapshot sets generation.
        sup.send(&IpcMessage::hello_snapshot(
            5,
            SnapshotEpdc::Y8,
            SnapshotPortrait::Direction(NativePortraitOrientation::Up),
            0,
            LaunchMode::Normal,
            false,
        ))
        .unwrap();
        let RecvOutcome::Message(hello) =
            app_sock.recv_timeout(Some(Duration::from_secs(1))).unwrap()
        else {
            panic!("expected HelloSnapshot");
        };
        core.handle_supervisor_message(&hello).unwrap();

        // SleepReq invokes sleep cover hook and returns SleepAck(cover_presented=true).
        sup.send(&IpcMessage::sleep_req(5, 1, true)).unwrap();
        let RecvOutcome::Message(sleep_msg) =
            app_sock.recv_timeout(Some(Duration::from_secs(1))).unwrap()
        else {
            panic!("expected SleepReq");
        };
        let sleep_ack = core
            .handle_supervisor_message(&sleep_msg)
            .unwrap()
            .expect("SleepAck");
        assert_eq!(sleep_ack.msg_type, IpcMsgType::SleepAck);
        assert!(sleep_ack.cover_presented());
        assert_eq!(core.phase(), LifecyclePhase::Sleeping);
        assert_eq!(core.runtime().app().screen, Screen::SleepCover);

        // Touch is silenced while sleeping.
        assert!(
            core.handle_touch(TouchEvent::Down {
                x: 400,
                y: 400,
                time_ms: 10,
            })
            .unwrap()
            .is_none()
        );

        // WakeReq restores Active phase and WakeAck.
        sup.send(&IpcMessage::wake_req(5, 1, None)).unwrap();
        let RecvOutcome::Message(wake_msg) =
            app_sock.recv_timeout(Some(Duration::from_secs(1))).unwrap()
        else {
            panic!("expected WakeReq");
        };
        let wake_ack = core
            .handle_supervisor_message(&wake_msg)
            .unwrap()
            .expect("WakeAck");
        assert_eq!(wake_ack.msg_type, IpcMsgType::WakeAck);
        assert_eq!(core.phase(), LifecyclePhase::Active);
    }

    #[test]
    fn print_typography_toggle_updates_layout_config_repaginates_persists_and_fits_both_devices() {
        for profile in [DeviceProfile::Scribe, DeviceProfile::Paperwhite6] {
            let (dir, mut rt) = make_runtime(profile, false);
            let _ = rt.render_frame(RefreshIntent::Auto).unwrap();

            let _ = rt
                .dispatch(Action::OpenReaderForBook {
                    book_id: "demo-0".to_owned(),
                    chapter_index: Some(0),
                })
                .unwrap();

            // Default ON across preferences, reader state, and all 4 LayoutConfig flags.
            assert!(rt.app().preferences.reader.print_typography);
            assert!(rt.app().reader.print_typography);
            let cfg_on = rt.app().reader.layout_config;
            assert!(cfg_on.punctuation_compression);
            assert!(cfg_on.cjk_latin_spacing);
            assert!(cfg_on.hanging_punctuation);
            assert!(cfg_on.optimal_line_break);

            // Bump font size so multi-page byte preservation is exercised when possible.
            let _ = rt.dispatch(Action::ReaderSetFontSize(30)).unwrap();
            if rt.app().reader.page_count() > 1 {
                let _ = rt
                    .dispatch(Action::ReaderNextPage { swipe: None })
                    .unwrap();
            }
            let before_byte = rt.app().reader.current_byte_offset();

            // Open Typography panel and verify layout fits cleanly without overflow on KSC & KPW6.
            let _ = rt
                .dispatch(Action::ReaderSetSubPanel(ReaderSubPanel::Typography))
                .unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());

            let theme = ThemeMetrics::for_profile(profile, false);
            let viewport_w = theme.logical_width as i32;
            let viewport_h = theme.logical_height as i32;
            for hb in &rt.arena().hit_boxes {
                let r = hb.touch_rect;
                assert!(
                    r.x >= 0 && r.y >= 0 && r.x + r.w <= viewport_w && r.y + r.h <= viewport_h,
                    "hit box {:?} overflows {profile:?} viewport ({viewport_w}x{viewport_h}): {r:?}",
                    hb.action
                );
            }
            let print_row = rt
                .arena()
                .hit_boxes
                .iter()
                .find(|hb| hb.action == Action::ReaderTogglePrintTypography)
                .expect("Print Typography toggle row must exist in Typography panel");
            let dark_row = rt
                .arena()
                .hit_boxes
                .iter()
                .find(|hb| hb.action == Action::ToggleDarkMode)
                .expect("Dark Mode toggle row must exist in Typography panel");
            let print_rect = print_row.touch_rect;
            let dark_rect = dark_row.touch_rect;
            let toolbar_top = viewport_h - (theme.toolbar_height as i32 + 34);
            assert!(
                print_rect.y >= theme.header_height as i32
                    && print_rect.y + print_rect.h <= dark_rect.y
                    && dark_rect.y + dark_rect.h <= toolbar_top,
                "Typography panel toggles overlap chrome on {profile:?}: print={print_rect:?}, dark={dark_rect:?}, header={}, toolbar_top={toolbar_top}",
                theme.header_height
            );

            // Toggle Print Typography OFF: updates LayoutConfig, preserves byte offset, persists.
            let _ = rt.dispatch(Action::ReaderTogglePrintTypography).unwrap();
            assert!(!rt.app().preferences.reader.print_typography);
            assert!(!rt.app().reader.print_typography);
            let cfg_off = rt.app().reader.layout_config;
            assert!(!cfg_off.punctuation_compression);
            assert!(!cfg_off.cjk_latin_spacing);
            assert!(!cfg_off.hanging_punctuation);
            assert!(!cfg_off.optimal_line_break);
            let cur_page = rt.app().reader.current_page().expect("active page");
            assert!(
                cur_page.byte_start <= before_byte && before_byte <= cur_page.byte_end,
                "repagination must preserve byte offset {before_byte} within [{}, {}]",
                cur_page.byte_start,
                cur_page.byte_end
            );

            // Reopen fresh WereadEinkApp from the same data_dir and verify persistence roundtrip.
            let reopened_cfg = EinkAppConfig {
                data_dir: dir.path().to_path_buf(),
                profile,
                demo: true,
                offline: true,
                initial_screen: Screen::Reader,
            };
            let (reopened_app, _, _) = WereadEinkApp::open(reopened_cfg, false).unwrap();
            assert!(!reopened_app.preferences.reader.print_typography);
            assert!(!reopened_app.reader.print_typography);
            assert!(!reopened_app.reader.layout_config.punctuation_compression);
            assert!(!reopened_app.reader.layout_config.cjk_latin_spacing);
            assert!(!reopened_app.reader.layout_config.hanging_punctuation);
            assert!(!reopened_app.reader.layout_config.optimal_line_break);

            // Toggle Print Typography back ON and verify flags + persistence + DU audit.
            let _ = rt.dispatch(Action::ReaderTogglePrintTypography).unwrap();
            assert!(rt.app().preferences.reader.print_typography);
            assert!(rt.app().reader.print_typography);
            let cfg_restored = rt.app().reader.layout_config;
            assert!(cfg_restored.punctuation_compression);
            assert!(cfg_restored.cjk_latin_spacing);
            assert!(cfg_restored.hanging_punctuation);
            assert!(cfg_restored.optimal_line_break);
            let stored: AppPreferences = rt
                .app()
                .store
                .setting("preferences")
                .unwrap()
                .expect("persisted preferences");
            assert!(stored.reader.print_typography);

            rt.backend().assert_min_touch_targets(rt.arena());
            rt.backend().assert_du_updates_strictly_binary();
        }
    }

    #[test]
    fn fast_first_screen_initial_frame_is_non_flashing_and_covers_full_panel_on_both_devices() {
        for profile in [DeviceProfile::Scribe, DeviceProfile::Paperwhite6] {
            let (_dir, rt) = make_runtime(profile, false);
            let (phys_w, phys_h) = rt.backend().geometry().canvas_size();
            let mut core = EventLoopCore::new(rt)
                .unwrap()
                .with_initial_refresh_intent(RefreshIntent::FastFirstScreen { fast_text: true });
            let plan = core.render_initial_frame().unwrap();
            assert!(
                !plan.flashing,
                "FastFirstScreen frame 0 must be non-flashing on {profile:?}"
            );
            assert!(
                !plan.active_regions().is_empty(),
                "FastFirstScreen frame 0 must emit at least one damage region on {profile:?}"
            );
            assert_eq!(
                plan.dirty_area(),
                (phys_w as u64) * (phys_h as u64),
                "FastFirstScreen frame 0 must cover 100% of the physical panel on {profile:?}"
            );
        }
    }
}

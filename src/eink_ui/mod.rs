//! Zero-Slint native Kindle E-ink frontend (`weread`) built directly on
//! `kindle-eink-ui`, `kindle-book-kit`, `kindle_fonts::SharedAssetStore`, and
//! `weread`'s core modules (`domain`, `store`, `source`, `jobs`, `demo`,
//! `preferences`, `statistics`, `importer`, `session`, `cache`).

pub mod backend_worker;
pub mod covers;
pub mod fonts;
pub mod reader_view;
pub mod screens;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use anyhow::Result;
use chrono::Utc;
use kindle_app_shell::{
    FULL_REFRESH_INTERVALS, ShelfSort, index_to_refresh_preset,
};
use kindle_book_kit::{
    FontChoice, PageTurnOutcome, PrelayoutPriority, ReaderGestureAction, search_chapters,
};
use kindle_eink_ui::app_runner::{load_shared_pinyin_dictionary, resolve_frontlight_capabilities};
use kindle_eink_ui::{
    AdmissionPolicy, AppContext, AppProxy, EinkApp, FontFamily, FrontlightControl, Gesture,
    GrayImageRef, KeyboardAction, KeyboardOutcome, RefreshIntent, TextInputState, ThemeMetrics, Ui,
};
use kindle_fonts::{FontSourceKind, discover_kindle_fonts};
use kindle_hw::gestures::TapZonePreset;
use kindle_hw::profile::DeviceProfile;
use kindle_hw::refresh::SwipeDirection;
use kindle_hw::refresh_policy::{RefreshPolicyConfig, RefreshPreset};
use kindle_hw::status::{SystemStatusProvider, SystemStatusSnapshot};
use kindle_ime::{Dictionary, ImeController};
use kindle_reader_kit::{
    BookmarkEntry, ControlProfile, NavigationRequest, PageScene, ReaderAction, ReaderDrawerState,
    ReaderDrawerTab, ReaderFontEntry, ReaderFontSource,
};
use kindle_text_layout::GlyphMeasurer;

use crate::demo;
use crate::domain::{
    Annotation, Book, BookMetadata, Bookmark, Chapter, ReadingPosition, ReadingSession,
    StorageSummary,
};
use crate::i18n;
use crate::importer;
use crate::preferences::{self, AppPreferences};
use crate::session::SessionFile;
use crate::statistics::{self, Report};
use crate::store::Store;

use backend_worker::{BackendWorker, chapter_html_path, format_account_label};
use covers::{CoverCache, build_qr_image};
use fonts::{LoadedFonts, load_shared_fonts};
pub use reader_view::render_unified_reader_view;
use reader_view::{
    ActiveThoughtModal, ParsedChapterContent, ReaderState, ReaderSubPanel, ThoughtsFilter,
    render_reader_screen,
};

/// Named timer ID for debounced reading-progress persistence (avoids per-turn SQLite fsync).
pub const TIMER_ID_FLUSH_PROGRESS: u64 = 100;
/// Coalesces bursts of background shelf cover arrivals into a single EPDC repaint.
pub const TIMER_ID_COVER_REFRESH: u64 = 101;

const SKILLS_FALLBACK_QR_URL: &str = "https://weread.qq.com/r/weread-skills";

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
    Settings,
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
            "notes" | "stats" | "statistics" | "aux" => Some(Self::Auxiliary),
            "settings" | "profile" => Some(Self::Settings),
            "sleep" | "sleep-cover" => Some(Self::SleepCover),
            _ => None,
        }
    }
}

/// Bottom navigation tabs (4 tabs: Shelf / Store / Notes / Settings).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NavTab {
    #[default]
    Library,
    Bookstore,
    Notes,
    Settings,
}

/// Bookshelf underline filter tabs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LibraryFilter {
    #[default]
    All,
    Reading,
    Unread,
    Finished,
    Local,
}

/// Detail catalog filter tabs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DetailFilter {
    #[default]
    All,
    Unread,
    Cached,
    Bookmarks,
}

/// Auxiliary sub-tabs (Notes | Statistics).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AuxTab {
    #[default]
    Notes,
    Statistics,
}

/// IME target identifier inside `kindle_ime::ImeController`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImeTarget {
    Search,
    InBookSearch,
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
#[derive(Clone, Debug)]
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
    SetLibrarySort(ShelfSort),
    ToggleSortPopover,
    ToggleShelfShowProgress,
    ToggleShelfShowBadge,
    ToggleShelfFilterOverflow,
    ToggleShelfJump,
    SetShelfJumpGroup(usize),
    SetLibraryPage(usize),
    FlushCoverRefresh,
    SyncBookshelf,

    // Bookstore / Search & IME
    FocusSearchInput,
    ClearSearchInput,
    ClearRecentQueries,
    ApplyRecentQuery(String),
    ExecuteSearch,
    SetSearchPage(usize),
    ToggleSearchJump,
    SetSearchJumpGroup(usize),
    Keyboard(KeyboardAction),

    // Book Detail
    ToggleDetailShelf,
    SetDetailFilter(DetailFilter),
    ToggleDetailSort,
    SetDetailPage(usize),
    ToggleDetailJump,
    SetDetailJumpGroup(usize),
    ToggleDetailSynopsisModal,
    DeleteDetailBookmark(String),

    // Settings
    SelectSettingsGroup(usize),
    CloseSettingsGroup,
    SelectRefreshPresetIndex(usize),
    SelectFullRefreshIndex(usize),
    TogglePortrait180,
    OpenTapZonesDialog,
    SelectTapZonePreset(TapZonePreset),
    RefreshDiscoveredFonts,
    OpenClearCacheDialog,
    ConfirmClearCache,
    OpenLogoutDialog,
    OpenExitDialog,
    CloseSettingsDialogs,

    // Unified kindle-reader-kit action dispatch
    Reader(ReaderAction),

    // Reader
    ReaderNextPage {
        swipe: Option<SwipeDirection>,
    },
    ReaderPrevPage {
        swipe: Option<SwipeDirection>,
    },
    ReaderToggleChrome,
    ReaderSetSubPanel(ReaderSubPanel),
    ReaderSetThoughtsFilter(ThoughtsFilter),
    ReaderCloseThoughtModal,
    ReaderOpenThoughtsDrawerFromModal,
    ReaderCloseInBookSearch,
    ReaderFocusInBookSearch,
    ReaderClearInBookSearch,
    ReaderExecuteInBookSearch,
    ReaderInBookSearchPage(usize),
    ReaderJumpInBookHit {
        chapter_index: u32,
        byte_offset: usize,
    },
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
    FlushReadingProgress,

    // Frontlight & Refresh Policy
    SetBrightness(u8),
    SetWarmth(u8),
    ApplyFrontlightPreset(u8, u8),
    SetRefreshPreset(RefreshPreset),
    SetFullRefreshCadence(u32),
    ManualCleanFlash,

    // Auth / OTP / Sign Out / Settings / Auxiliary
    RefreshQrCode,
    AuthOtpDigit(char),
    AuthOtpBackspace,
    AuthOtpClear,
    AuthOtpSubmit,
    SignOut,
    SyncChapterSocial,
    SyncStatistics,
    EnableOfflineDemo,
    SetNotesPage(usize),
    ToggleDarkMode,
    TogglePreference(&'static str),
    ImportLocalFiles,
    ClearToast,
    Quit,

    // Async backend completion events (sent from `BackendWorker` via `AppProxy`)
    BackendQrChallenge {
        generation: u64,
        uid: String,
        confirm_url: String,
    },
    BackendQrNeedCode {
        generation: u64,
        uid: String,
    },
    BackendQrCodeMismatch {
        generation: u64,
    },
    BackendQrStatus {
        generation: u64,
        status: String,
    },
    BackendQrExpired {
        generation: u64,
    },
    BackendQrError {
        generation: u64,
        message: String,
    },
    BackendLoginSucceeded {
        account_label: String,
    },
    BackendShelfSynced {
        book_count: usize,
    },
    BackendSearchResults {
        query: String,
        books: Vec<BookMetadata>,
    },
    BackendBookDetailReady {
        book_id: String,
    },
    BackendBookDetailFailed {
        book_id: String,
        message: String,
    },
    BackendChapterReady {
        book_id: String,
        chapter_index: u32,
    },
    BackendChapterFailed {
        book_id: String,
        chapter_index: u32,
        message: String,
    },
    BackendInlineImageReady {
        book_id: String,
        chapter_index: u32,
        image_id: String,
        image: GrayImageRef,
    },
    BackendNeighborParsed {
        book_id: String,
        chapter_index: u32,
        content: ParsedChapterContent,
    },
    BackendAnnotationsSynced {
        book_id: String,
        chapter_index: u32,
        count: usize,
    },
    BackendStatisticsSynced,
    BackendCoverReady {
        book_id: String,
        image: GrayImageRef,
    },
    BackendCoverMissing {
        book_id: String,
    },
    BackendLocalImportDone {
        imported_count: usize,
    },
    BackendError {
        message: String,
    },
}

/// Complete native `kindle-eink-ui` WeRead application state implementing [`EinkApp`].
pub struct WereadEinkApp {
    pub data_dir: PathBuf,
    pub store: Store,
    pub covers: CoverCache,
    pub backend: BackendWorker,
    pub preferences: AppPreferences,
    pub demo_mode: bool,
    pub offline: bool,

    pub screen: Screen,
    pub prev_screen_before_sleep: Screen,

    // System status bar (B1: time / Wi-Fi / battery, cached via sysfs TTL).
    pub status_provider: SystemStatusProvider,
    pub status_snapshot: SystemStatusSnapshot,

    // Library state
    pub library_books: Vec<BookMetadata>,
    pub library_filter: LibraryFilter,
    pub library_sort: ShelfSort,
    pub library_page: usize,
    pub show_sort_popover: bool,
    pub shelf_show_progress: bool,
    pub shelf_show_badge: bool,
    pub shelf_filter_overflow_open: bool,
    pub shelf_jump_open: bool,
    pub shelf_jump_group: usize,

    // Bookstore / Search & IME state
    pub search_input: TextInputState,
    pub ime: ImeController<ImeTarget>,
    pub search_results: Vec<BookMetadata>,
    pub recent_queries: Vec<String>,
    pub search_page: usize,
    pub search_jump_open: bool,
    pub search_jump_group: usize,

    // Detail state
    pub detail_book: Option<Book>,
    pub detail_position: Option<ReadingPosition>,
    pub detail_chapters: Vec<Chapter>,
    pub detail_bookmarks: Vec<Bookmark>,
    pub detail_filter: DetailFilter,
    pub detail_sort_asc: bool,
    pub detail_page: usize,
    pub detail_jump_open: bool,
    pub detail_jump_group: usize,
    pub detail_synopsis_open: bool,

    // Settings state
    pub settings_active_group: Option<usize>,
    pub tap_zone_preset: TapZonePreset,
    pub show_tap_zones_dialog: bool,
    pub show_clear_cache_dialog: bool,
    pub show_logout_dialog: bool,
    pub show_exit_dialog: bool,

    // Reader state
    pub reader: ReaderState,
    pub sans_measurer: Arc<dyn GlyphMeasurer + Send + Sync>,
    pub serif_measurer: Arc<dyn GlyphMeasurer + Send + Sync>,

    // Hardware control state
    pub frontlight: FrontlightControl,
    pub refresh_preset: RefreshPreset,
    pub full_refresh_every: u32,

    // Auth / QR / OTP state
    pub auth_qr_uid: String,
    pub auth_qr_payload: String,
    pub auth_qr_image: Option<GrayImageRef>,
    pub auth_qr_generation: u64,
    pub auth_need_otp: bool,
    pub auth_otp_digits: String,
    pub auth_otp_submitting: bool,
    pub auth_status: String,
    pub account_label: String,

    // Auxiliary state (Notes / Stats)
    pub aux_tab: AuxTab,
    pub all_notes: Vec<NoteEntry>,
    pub notes_page: usize,
    pub stats_report: Report,
    pub storage_summary: StorageSummary,
    pub import_candidates: Vec<PathBuf>,

    // Font store metadata & lazily discovered fonts
    pub shared_store_root: PathBuf,
    pub font_source_label: String,
    pub font_fingerprint: u64,
    pub discovered_fonts: Vec<ReaderFontEntry>,
    pub fonts_discovered: bool,

    // Transient UI state
    pub toast: Option<String>,
    pub theme_snapshot: ThemeMetrics,
}

impl WereadEinkApp {
    /// Initialize the full native application with `SharedFontBundle` font
    /// loading, SQLite `Store`, byte-bounded `CoverCache`, `BackendWorker`, and
    /// initial screen setup.
    ///
    /// Returns `(WereadEinkApp, FontRegistry, ThemeMetrics)` ready to pass into
    /// `EinkRuntime::new(app, backend, theme).with_fonts(registry)`.
    pub fn open(
        config: EinkAppConfig,
        load_real_fonts: bool,
    ) -> Result<(Self, kindle_eink_ui::FontRegistry, ThemeMetrics)> {
        fs::create_dir_all(&config.data_dir)?;
        let db_name = if config.demo {
            "demo-library.sqlite"
        } else {
            "library.sqlite"
        };
        let db_path = config.data_dir.join(db_name);
        let store = Store::open(&db_path)?;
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
        let caps = resolve_frontlight_capabilities(config.profile);
        let mut frontlight = FrontlightControl::new(caps);
        if caps.brightness {
            frontlight.set_brightness(10);
        }
        if caps.warmth {
            frontlight.set_warmth(6);
        }

        // Defer CoverCache::open (second SQLite DB) and cover image decoding
        // until after Frame #1 paints so cold/warm startup skips cover I/O.
        let is_scribe = matches!(
            config.profile,
            DeviceProfile::Scribe
                | DeviceProfile::Scribe2
                | DeviceProfile::Scribe3
                | DeviceProfile::Scribe3NoFrontlight
        );
        let covers = CoverCache::for_device(is_scribe);
        let persisted_session = if config.demo {
            None
        } else {
            SessionFile::new(&config.data_dir).load().ok().flatten()
        };
        let account_label = persisted_session
            .as_ref()
            .filter(|s| s.is_configured())
            .map(format_account_label)
            .unwrap_or_else(|| {
                if config.demo {
                    i18n::text("demo_account_offline")
                } else {
                    i18n::text("not_signed_in")
                }
            });

        let backend = BackendWorker::new(
            config.data_dir.clone(),
            db_path,
            config.offline || config.demo,
            persisted_session,
        );

        let mut reader = ReaderState::empty(config.profile, &config.data_dir);
        let tap_zone_preset = tap_zone_preset_from_str(&preferences.reader.tap_mode);
        reader.controller.set_tap_zone_preset(tap_zone_preset);
        reader.unified.set_tap_zone_preset(tap_zone_preset);
        reader.font_family = if preferences.reader.font == "hei" {
            FontFamily::Sans
        } else {
            FontFamily::Serif
        };
        reader.font_size_px = (preferences.reader.font_size as u16).clamp(14, 48);
        reader.print_typography = preferences.reader.print_typography;
        reader.can_sync_thoughts = !config.offline && !config.demo && backend.is_authenticated();

        let shared_store_root = loaded_fonts.shared_store_root.clone();
        let font_source_label = loaded_fonts.source_label();
        let font_fingerprint = loaded_fonts.font_fingerprint;
        let sans_measurer = Arc::clone(&loaded_fonts.sans_measurer);
        let serif_measurer = Arc::clone(&loaded_fonts.serif_measurer);
        let font_registry = loaded_fonts.registry;
        let full_refresh_every = preferences.reader.refresh_interval.min(20);
        let mut status_provider = SystemStatusProvider::new();
        let status_snapshot = status_provider.snapshot(Instant::now());

        let mut app = Self {
            data_dir: config.data_dir,
            store,
            covers,
            backend,
            preferences,
            demo_mode: config.demo,
            offline: config.offline,
            screen: Screen::Library,
            prev_screen_before_sleep: Screen::Library,
            status_provider,
            status_snapshot,
            library_books: Vec::new(),
            library_filter: LibraryFilter::All,
            library_sort: ShelfSort::Recent,
            library_page: 0,
            show_sort_popover: false,
            shelf_show_progress: true,
            shelf_show_badge: true,
            shelf_filter_overflow_open: false,
            shelf_jump_open: false,
            shelf_jump_group: 0,
            search_input: TextInputState::new(i18n::text_ref("search_hint"))
                .with_policy(AdmissionPolicy::search_query(128, 64)),
            ime: ImeController::new(),
            search_results: Vec::new(),
            recent_queries: Vec::new(),
            search_page: 0,
            search_jump_open: false,
            search_jump_group: 0,
            detail_book: None,
            detail_position: None,
            detail_chapters: Vec::new(),
            detail_bookmarks: Vec::new(),
            detail_filter: DetailFilter::All,
            detail_sort_asc: true,
            detail_page: 0,
            detail_jump_open: false,
            detail_jump_group: 0,
            detail_synopsis_open: false,
            settings_active_group: is_scribe.then_some(0),
            tap_zone_preset,
            show_tap_zones_dialog: false,
            show_clear_cache_dialog: false,
            show_logout_dialog: false,
            show_exit_dialog: false,
            reader,
            sans_measurer,
            serif_measurer,
            frontlight,
            refresh_preset: RefreshPreset::Normal,
            full_refresh_every,
            auth_qr_uid: String::new(),
            auth_qr_payload: String::new(),
            auth_qr_image: None,
            auth_qr_generation: 0,
            auth_need_otp: false,
            auth_otp_digits: String::new(),
            auth_otp_submitting: false,
            auth_status: String::new(),
            account_label,
            aux_tab: AuxTab::Notes,
            all_notes: Vec::new(),
            notes_page: 0,
            stats_report: Report::default(),
            storage_summary: StorageSummary::default(),
            import_candidates: Vec::new(),
            shared_store_root,
            font_source_label,
            font_fingerprint,
            // Defer cold-disk font directory traversal until after Frame #1
            // (`WarmStartupDeferred`, Settings, or Reader font picker).
            discovered_fonts: Vec::new(),
            fonts_discovered: false,
            toast: None,
            theme_snapshot: theme,
        };

        app.sync_reader_display_settings();
        app.reload_library_startup();
        app.navigate_initial_screen(config.initial_screen, &theme);

        Ok((app, font_registry, theme))
    }

    pub fn ensure_fonts_discovered(&mut self) {
        if !self.fonts_discovered {
            self.discovered_fonts = load_discovered_fonts(&self.shared_store_root);
            self.fonts_discovered = true;
        }
    }

    fn sync_reader_display_settings(&mut self) {
        let d = &mut self.reader.unified.panel.display;
        d.dark_mode = self.preferences.dark_mode;
        d.set_brightness(self.frontlight.brightness());
        d.set_warmth(self.frontlight.warmth());
        d.supports_frontlight = self.frontlight.capabilities().brightness;
        d.supports_warmth = self.frontlight.capabilities().warmth;
        d.refresh_preset = self.refresh_preset;
        d.full_refresh_every = self.full_refresh_every;
        self.reader.can_sync_thoughts =
            !self.offline && !self.demo_mode && self.backend.is_authenticated();
        if !self.reader.book_id.is_empty() {
            self.reader.refresh_app_config();
        }
    }

    /// Attach the live `EventLoopCore` [`AppProxy`] so background network jobs
    /// wake the event loop immediately upon completion.
    pub fn attach_proxy(&self, proxy: AppProxy<Action>) {
        self.backend.attach_proxy(proxy);
    }

    pub fn dictionary(&self) -> &'static Dictionary {
        static SHARED_DICT: OnceLock<Dictionary> = OnceLock::new();
        SHARED_DICT.get_or_init(|| load_shared_pinyin_dictionary(Some(&self.data_dir)))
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
                self.begin_qr_login();
                self.screen = Screen::Auth;
            }
            Screen::Auxiliary => {
                self.reload_auxiliary_data();
                self.screen = Screen::Auxiliary;
            }
            Screen::Settings => {
                self.ensure_fonts_discovered();
                self.reload_auxiliary_data();
                self.screen = Screen::Settings;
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

    /// Ensure the active reader chapter spans multiple pages for honest
    /// continuous page-turn benchmarking when a short demo chapter fits on 1 page
    /// on Kindle Scribe (`930x1240`). Invoked strictly AFTER Frame #1 completes.
    pub fn ensure_multi_page_bench_chapter(&mut self, theme: &ThemeMetrics) {
        if self.screen != Screen::Reader || self.reader.page_count() >= 12 {
            return;
        }
        let seed_text = if self.reader.source.trim().is_empty() {
            "晋太元中，武陵人捕鱼为业。缘溪行，忘路之远近。忽逢桃花林，夹岸数百步，中无杂树，芳草鲜美，落英缤纷。"
                .to_owned()
        } else {
            self.reader.source.to_string()
        };
        let mut expanded = String::with_capacity(seed_text.len() * 24);
        for para_idx in 0..24 {
            if para_idx > 0 {
                expanded.push_str("\n\n");
            }
            expanded.push_str(&seed_text);
        }
        self.reader.source = Arc::from(expanded);
        let measurer = self.active_measurer();
        let _ = self.reader.repaginate(theme, measurer, Some(0));
    }

    /// Startup Frame #1 path: read book metadata only without opening the
    /// cover SQLite cache, decoding covers, or cloning into `search_results`.
    pub fn reload_library_startup(&mut self) {
        self.library_books = self.store.book_metadata().unwrap_or_default();
    }

    /// Dispatch off-UI-thread cover disk-probe / network-fetch + `WRG8` decode
    /// for books visible on the current shelf page (zero JPEG/PNG/WRG8 I/O on UI thread).
    fn is_book_visible_on_current_shelf_page(&self, book_id: &str) -> bool {
        let page_size = screens::library_page_size(&self.theme_snapshot);
        let filtered = self.filtered_library_books();
        let total_pages = filtered.len().div_ceil(page_size).max(1);
        let page = self.library_page.min(total_pages - 1);
        let start = page * page_size;
        let end = (start + page_size).min(filtered.len());
        filtered[start..end].iter().any(|b| b.id == book_id)
    }

    pub fn warm_visible_covers(&mut self) -> usize {
        let page_size = screens::library_page_size(&self.theme_snapshot);
        let filtered = self.filtered_library_books();
        let total_pages = filtered.len().div_ceil(page_size).max(1);
        let page = self.library_page.min(total_pages - 1);

        // Warm current page first, then adjacent pages (`page + 1`, `page - 1`)
        // so continuous left/right shelf paging hits RAM 100% with zero disk/network lag.
        let mut pages_to_warm = Vec::with_capacity(3);
        pages_to_warm.push(page);
        if page + 1 < total_pages {
            pages_to_warm.push(page + 1);
        }
        if page > 0 {
            pages_to_warm.push(page - 1);
        }

        let mut targets: Vec<(String, String)> = Vec::with_capacity(page_size * pages_to_warm.len());
        for p in pages_to_warm {
            let start = p * page_size;
            let end = (start + page_size).min(filtered.len());
            for b in &filtered[start..end] {
                targets.push((b.id.clone(), b.cover_url.clone()));
            }
        }

        let mut scheduled = 0usize;
        for (id, url) in targets {
            if !self.covers.is_probed(&id) && !url.is_empty() {
                self.backend.load_or_fetch_cover(id, url);
                scheduled += 1;
            }
        }
        scheduled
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
                LibraryFilter::Finished => b.finished || b.progress >= 0.995,
                LibraryFilter::Local => b.source == "local" || b.source == "demo",
            })
            .collect();

        match self.library_sort {
            ShelfSort::Recent => {}
            ShelfSort::Updated => items.sort_by(|a, b| b.updated.cmp(&a.updated)),
            ShelfSort::Title => items.sort_by(|a, b| a.title.cmp(&b.title)),
            ShelfSort::Progress => items.sort_by(|a, b| {
                b.progress
                    .partial_cmp(&a.progress)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
        }
        items
    }

    pub fn run_in_book_search(&mut self) {
        let query = self.reader.in_book_search_input.text().trim().to_owned();
        if query.is_empty() || self.reader.book_id.is_empty() {
            self.reader.in_book_search_hits.clear();
            self.reader.in_book_search_page = 0;
            return;
        }
        let mut chapters_data: Vec<(usize, String)> = Vec::new();
        for ch in &self.reader.chapters {
            if ch.index == self.reader.chapter_index {
                chapters_data.push((ch.index as usize, self.reader.source.to_string()));
            } else if let Ok(Some(body)) = self.store.chapter_body(&self.reader.book_id, ch.index)
                && !body.trim().is_empty()
            {
                chapters_data.push((ch.index as usize, body));
            }
        }
        if chapters_data.is_empty() && !self.reader.source.trim().is_empty() {
            chapters_data.push((
                self.reader.chapter_index as usize,
                self.reader.source.to_string(),
            ));
        }
        let refs: Vec<(usize, &str)> = chapters_data
            .iter()
            .map(|(idx, body)| (*idx, body.as_str()))
            .collect();
        self.reader.in_book_search_hits = search_chapters(refs, &query, 24, 120);
        self.reader.in_book_search_page = 0;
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
            if !self.offline && !self.demo_mode && self.backend.is_authenticated() {
                self.backend.search_remote(query);
            }
        }
        self.search_page = 0;
    }

    pub fn open_detail(&mut self, book_id: &str) {
        self.detail_book = self.store.book(book_id).ok().flatten();
        self.detail_position = self.store.position(book_id).ok().flatten();
        if let Some(ref b) = self.detail_book
            && !self.covers.is_probed(&b.id)
            && !b.cover_url.is_empty()
        {
            self.backend
                .load_or_fetch_cover(b.id.clone(), b.cover_url.clone());
        }
        self.detail_chapters = self.store.chapter_metadata(book_id).unwrap_or_default();
        self.detail_bookmarks = load_bounded_bookmarks(&self.store, book_id, 64);
        self.detail_filter = DetailFilter::All;
        self.detail_sort_asc = true;
        self.detail_page = 0;
        self.detail_jump_open = false;
        self.detail_jump_group = 0;
        self.detail_synopsis_open = false;
        self.screen = Screen::Detail;
        self.show_sort_popover = false;
        if !self.offline && !self.demo_mode && self.backend.is_authenticated() {
            self.backend.fetch_book_detail(book_id.to_owned());
        }
    }

    pub fn open_reader(
        &mut self,
        book_id: &str,
        chapter_override: Option<u32>,
        theme: &ThemeMetrics,
    ) {
        self.flush_reader_progress_local();
        self.reader.ensure_ink_loaded();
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

        let book_title = book
            .as_ref()
            .map_or_else(|| book_id.to_owned(), |b| b.title.clone());
        self.reader.book_id = book_id.to_owned();
        self.reader.book_title = book_title.clone();
        self.reader.book_author = book.as_ref().map_or_else(String::new, |b| b.author.clone());
        let chapter_count = chapters.len().max(1);
        self.reader.chapters = chapters;
        self.reader.bookmarks = load_bounded_bookmarks(&self.store, book_id, 64);
        self.reader.annotations = load_bounded_annotations(&self.store, book_id, 64);
        self.reader.chrome_visible = false;
        self.reader.sub_panel = ReaderSubPanel::None;
        self.reader.toc_page = 0;
        self.reader.notes_page = 0;
        self.reader.reset_for_book(book_id, &book_title, chapter_count);
        self.reader.controller.set_tap_zone_preset(self.tap_zone_preset);
        self.reader.unified.set_tap_zone_preset(self.tap_zone_preset);
        self.sync_reader_display_settings();

        self.load_reader_chapter(target_chapter, target_char, false, theme);
        self.sync_unified_bookmarks();
        self.screen = Screen::Reader;
        self.show_sort_popover = false;
    }

    fn load_reader_chapter(
        &mut self,
        chapter_index: u32,
        char_offset: u32,
        start_at_end: bool,
        theme: &ThemeMetrics,
    ) {
        let clamped_idx = if self.reader.chapters.is_empty() {
            chapter_index
        } else {
            chapter_index.min(self.reader.chapters.len().saturating_sub(1) as u32)
        };

        let chapter_meta = self
            .reader
            .chapters
            .iter()
            .find(|c| c.index == clamped_idx)
            .cloned();

        let chapter_title = chapter_meta
            .as_ref()
            .map(|c| c.title.clone())
            .or_else(|| {
                self.store
                    .chapter_title(&self.reader.book_id, clamped_idx)
                    .ok()
                    .flatten()
            })
            .unwrap_or_else(|| {
                i18n::format("chapter_label", &[("index", (clamped_idx + 1).to_string())])
            });

        let cached_body = self
            .store
            .chapter_body(&self.reader.book_id, clamped_idx)
            .ok()
            .flatten()
            .filter(|text| !text.trim().is_empty());

        let cached_html = fs::read_to_string(chapter_html_path(
            &self.data_dir,
            &self.reader.book_id,
            clamped_idx,
        ))
        .ok()
        .filter(|h| !h.trim().is_empty());

        let is_missing_body = cached_body.is_none() && cached_html.is_none();
        let body = cached_body.unwrap_or_else(|| {
            if !self.offline && !self.demo_mode && self.backend.is_authenticated() {
                format!("{}\n\n{}", chapter_title, i18n::text("loading_chapter"))
            } else {
                format!("{}\n\n{}", chapter_title, i18n::text("no_content"))
            }
        });

        self.reader.chapter_index = clamped_idx;
        self.reader.chapter_title = chapter_title;

        // Adopt pre-laid-out `Arc<LaidOutPage>` pages from `ChapterPrelayoutWorker`
        // for BOTH plain-text and pre-parsed HTML chapters!
        let config = self.reader.build_layout_config(theme);
        let preparsed = self.reader.preparsed_neighbors.remove(&clamped_idx);
        let prelaid = if !is_missing_body {
            self.reader.take_prelaid_chapter(clamped_idx, theme)
        } else {
            None
        };

        if let Some(parsed) = preparsed {
            let has_images = !parsed.image_anchors.is_empty();
            self.reader.apply_parsed_chapter_content(parsed, theme);
            if !has_images && let Some(prelaid_ch) = prelaid.as_ref() {
                let target_byte = if start_at_end {
                    None
                } else {
                    Some(self.reader.byte_offset_for_char(char_offset))
                };
                let _ = self.reader.install_prelayout_chapter(
                    clamped_idx,
                    prelaid_ch.pages.clone(),
                    prelaid_ch.total_bytes,
                    config,
                    target_byte,
                    start_at_end,
                    theme,
                );
            } else {
                let target_byte = if start_at_end {
                    self.reader.source.len()
                } else {
                    self.reader.byte_offset_for_char(char_offset)
                };
                let measurer = self.active_measurer();
                let _ = self
                    .reader
                    .repaginate(theme, measurer, Some(target_byte));
                if start_at_end && self.reader.page_count() > 1 {
                    let last = self.reader.page_count() - 1;
                    let _ = self.reader.controller.jump_to_page(last, Instant::now());
                    self.reader.sync_unified_controller();
                }
            }
        } else if cached_html.is_none()
            && !is_missing_body
            && let Some(prelaid_ch) = prelaid
        {
            self.reader.set_chapter_content(None, &body, theme);
            let target_byte = if start_at_end {
                None
            } else {
                Some(self.reader.byte_offset_for_char(char_offset))
            };
            let _ = self.reader.install_prelayout_chapter(
                clamped_idx,
                prelaid_ch.pages,
                prelaid_ch.total_bytes,
                config,
                target_byte,
                start_at_end,
                theme,
            );
        } else {
            self.reader
                .set_chapter_content(cached_html.as_deref(), &body, theme);
            let target_byte = if start_at_end {
                self.reader.source.len()
            } else {
                self.reader.byte_offset_for_char(char_offset)
            };
            let measurer = self.active_measurer();
            let _ = self
                .reader
                .repaginate(theme, measurer, Some(target_byte));
            if start_at_end && self.reader.page_count() > 1 {
                let last = self.reader.page_count() - 1;
                let _ = self.reader.controller.jump_to_page(last, Instant::now());
                self.reader.sync_unified_controller();
            }
        }

        // Fetch inline chapter illustration images off the UI thread when present.
        if !self.reader.image_anchors.is_empty()
            && !self.offline
            && !self.demo_mode
            && self.backend.is_authenticated()
        {
            self.backend.fetch_chapter_images(
                self.reader.book_id.clone(),
                clamped_idx,
                self.reader.image_anchors.clone(),
            );
        }

        // If body is missing locally and online, request async chapter download.
        if is_missing_body && !self.offline && !self.demo_mode && self.backend.is_authenticated() {
            let uid = chapter_meta
                .as_ref()
                .map(|c| c.id.clone())
                .or_else(|| {
                    self.store
                        .chapter_uid(&self.reader.book_id, clamped_idx)
                        .ok()
                        .flatten()
                })
                .unwrap_or_default();
            if !uid.is_empty() {
                self.backend
                    .fetch_chapter(self.reader.book_id.clone(), clamped_idx, uid);
            } else {
                // Local catalog is missing (e.g. opened directly from shelf before
                // visiting book detail): fetch book metadata + TOC first so
                // `BackendBookDetailReady` can resolve `chapter_uid` and fetch body.
                self.backend.fetch_book_detail(self.reader.book_id.clone());
            }
        }

        // Enqueue neighboring chapters (both plain text AND HTML sidecars) into
        // `ChapterPrelayoutWorker` for instant chapter transitions.
        self.sync_unified_bookmarks();
        self.enqueue_neighbor_chapters(theme);
    }

    fn enqueue_neighbor_chapters(&mut self, theme: &ThemeMetrics) {
        if self.reader.book_id.is_empty() {
            return;
        }
        let next_idx = self.reader.chapter_index.saturating_add(1);
        let mut next_plain = None;
        if (next_idx as usize) < self.reader.chapters.len() {
            let html_path = chapter_html_path(&self.data_dir, &self.reader.book_id, next_idx);
            if html_path.is_file() {
                self.backend.preparse_neighbor_chapter(
                    self.reader.book_id.clone(),
                    next_idx,
                    theme.palette.secondary,
                    theme.palette.pale,
                    theme.palette.muted,
                );
            } else {
                next_plain = self
                    .store
                    .chapter_body(&self.reader.book_id, next_idx)
                    .ok()
                    .flatten()
                    .filter(|s| !s.trim().is_empty())
                    .map(Arc::<str>::from);
            }
        }

        let mut prev_plain = None;
        if self.reader.chapter_index > 0 {
            let prev_idx = self.reader.chapter_index - 1;
            let html_path = chapter_html_path(&self.data_dir, &self.reader.book_id, prev_idx);
            if html_path.is_file() {
                self.backend.preparse_neighbor_chapter(
                    self.reader.book_id.clone(),
                    prev_idx,
                    theme.palette.secondary,
                    theme.palette.pale,
                    theme.palette.muted,
                );
            } else {
                prev_plain = self
                    .store
                    .chapter_body(&self.reader.book_id, prev_idx)
                    .ok()
                    .flatten()
                    .filter(|s| !s.trim().is_empty())
                    .map(Arc::<str>::from);
            }
        }

        let measurer = self.active_measurer();
        self.reader
            .enqueue_neighbor_prelayout(theme, measurer, next_plain, prev_plain);
    }

    /// Persist dirty reading progress, real active reading duration
    /// (`reading_sessions`), and EMR ink annotations locally (and schedule
    /// async cloud progress upload with real `elapsed_seconds` when online).
    pub fn flush_reader_progress_local(&mut self) {
        self.flush_reader_progress_at(Instant::now());
    }

    /// True only when direct Scribe EMR stylus ink annotation should be active:
    /// on the Reader screen, with chrome/menus hidden, and the EMR ink toggle on.
    pub fn is_ink_drawing_active(&self) -> bool {
        self.screen == Screen::Reader
            && !self.reader.chrome_visible
            && matches!(
                self.reader.unified.panel.profile,
                ControlProfile::Text(ref txt) if txt.emr_ink_enabled
            )
    }

    /// Record a Scribe Wacom EMR stylus event directly into `InkAnnotationStore`
    /// on pen-up so strokes are never lost if the user sleeps or exits without
    /// triggering another UI repaint.
    pub fn record_stylus_event(&mut self, ev: kindle_eink_ui::StylusEvent) {
        use kindle_eink_ui::stylus::{StylusEvent, StylusPoint, StylusStroke, StylusTool};
        use kindle_hw::refresh::PhysicalRect;

        if !self.is_ink_drawing_active() {
            self.reader.active_stylus_stroke = None;
            return;
        }
        let Some(page_key) = self.reader.current_annotation_key() else {
            self.reader.active_stylus_stroke = None;
            return;
        };
        match ev {
            StylusEvent::Down(sample) => {
                let mut stroke =
                    StylusStroke::new(sample.tool, sample.max_pressure, 1.5, 4.5, 16.0, 0);
                stroke.push(StylusPoint::from_sample(sample));
                self.reader.active_stylus_stroke = Some(stroke);
            }
            StylusEvent::Move(sample) => {
                if let Some(stroke) = self.reader.active_stylus_stroke.as_mut() {
                    stroke.push(StylusPoint::from_sample(sample));
                }
            }
            StylusEvent::Up(sample) => {
                if let Some(mut stroke) = self.reader.active_stylus_stroke.take() {
                    stroke.push(StylusPoint::from_sample(sample));
                    match stroke.tool {
                        StylusTool::Pen => {
                            self.reader.ink_store.add_stroke(page_key, stroke);
                        }
                        StylusTool::Rubber => {
                            if let Some(bounds) = stroke.bounds() {
                                let expanded = PhysicalRect {
                                    x: bounds.x.saturating_sub(16),
                                    y: bounds.y.saturating_sub(16),
                                    width: bounds.width.saturating_add(32),
                                    height: bounds.height.saturating_add(32),
                                };
                                self.reader
                                    .ink_store
                                    .erase_strokes_in_rect(&page_key, expanded);
                            }
                        }
                    }
                }
            }
            StylusEvent::Hover(_) | StylusEvent::HoverEnd { .. } => {}
        }
    }

    /// Deterministic variant of [`Self::flush_reader_progress_local`] taking
    /// an explicit [`Instant`] (for unit-testing real `elapsed_seconds` tracking).
    pub fn flush_reader_progress_at(&mut self, now: Instant) -> u32 {
        self.reader.save_ink_if_dirty();
        if self.reader.book_id.is_empty() {
            return 0;
        }
        let (total_elapsed, delta_elapsed) = self.reader.take_reading_elapsed_delta(now);
        if total_elapsed > 0
            && let Some(started_at) = self.reader.session_started_utc
            && !self.reader.session_id.is_empty()
        {
            let session = ReadingSession {
                id: self.reader.session_id.clone(),
                book_id: self.reader.book_id.clone(),
                started_at,
                ended_at: started_at.saturating_add(total_elapsed as i64),
                seconds: total_elapsed,
            };
            let _ = self.store.record_session(&session);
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
        self.reader.controller.mark_flushed();
        self.reader.unified.mark_progress_flushed();

        if !self.offline && !self.demo_mode && self.backend.is_authenticated() {
            let uid = self
                .reader
                .chapters
                .iter()
                .find(|c| c.index == self.reader.chapter_index)
                .map(|c| c.id.clone())
                .or_else(|| {
                    self.store
                        .chapter_uid(&self.reader.book_id, self.reader.chapter_index)
                        .ok()
                        .flatten()
                })
                .unwrap_or_default();
            if !uid.is_empty() {
                self.backend.upload_progress(
                    self.reader.book_id.clone(),
                    uid,
                    self.reader.chapter_index,
                    pos.char_offset,
                    (progress * 100.0).round() as u32,
                    delta_elapsed,
                );
            }
        }
        delta_elapsed
    }

    fn flush_reader_progress_and_cancel_timer(&mut self, ctx: &mut AppContext<Action>) {
        ctx.cancel_timer(TIMER_ID_FLUSH_PROGRESS);
        if self.reader.controller.is_dirty() || self.reader.ink_store.is_dirty() {
            self.flush_reader_progress_local();
        }
    }

    fn schedule_or_flush_after_turn(&mut self, ctx: &mut AppContext<Action>) {
        let now = Instant::now();
        if self.reader.controller.poll_flush_due(now).is_some() {
            self.flush_reader_progress_and_cancel_timer(ctx);
        } else {
            let delay = self.reader.controller.flush_policy().idle_debounce;
            ctx.schedule_timer(
                TIMER_ID_FLUSH_PROGRESS,
                delay,
                Action::FlushReadingProgress,
            );
        }
    }

    fn sync_unified_bookmarks(&mut self) {
        let entries: Vec<BookmarkEntry> = self
            .reader
            .bookmarks
            .iter()
            .map(|bm| {
                let ch_title = self
                    .reader
                    .chapters
                    .iter()
                    .find(|c| c.index == bm.chapter_index)
                    .map(|c| c.title.clone())
                    .unwrap_or_else(|| {
                        i18n::format(
                            "chapter_label",
                            &[("index", (bm.chapter_index + 1).to_string())],
                        )
                    });
                let in_current_chapter = bm.chapter_index == self.reader.chapter_index;
                let page_index = if in_current_chapter {
                    self.reader.page_index_for_char_offset(bm.char_offset)
                } else {
                    0
                };
                let label = if bm.label.trim().is_empty() {
                    ch_title.clone()
                } else {
                    bm.label.clone()
                };
                let location_meta = if in_current_chapter {
                    let page_str = i18n::format(
                        "suite.list.jump_page_fmt",
                        &[("page", (page_index + 1).to_string())],
                    );
                    if label.starts_with(&ch_title) {
                        page_str
                    } else {
                        format!("{ch_title} · {page_str}")
                    }
                } else if label == ch_title {
                    i18n::format(
                        "chapter_label",
                        &[("index", (bm.chapter_index + 1).to_string())],
                    )
                } else {
                    ch_title
                };
                BookmarkEntry {
                    chapter_index: bm.chapter_index as usize,
                    page_index,
                    byte_offset: bm.char_offset as usize,
                    label,
                    location_meta,
                    deleted: false,
                }
            })
            .collect();
        self.reader.unified.set_bookmarks(entries);
    }

    fn toggle_current_bookmark(&mut self) {
        if self.reader.book_id.is_empty() {
            return;
        }
        let (cur_char, page_end_char) = self.reader.current_page_char_range();
        let existing_id = self
            .reader
            .bookmarks
            .iter()
            .find(|bm| {
                bm.chapter_index == self.reader.chapter_index
                    && ((bm.char_offset >= cur_char && bm.char_offset <= page_end_char)
                        || bm.char_offset.abs_diff(cur_char) < 256)
            })
            .map(|bm| bm.id.clone());

        if let Some(id) = existing_id {
            let _ = self.store.delete_bookmark(&id);
            self.toast = Some(i18n::text("bookmark_removed"));
        } else {
            let excerpt = self.reader.current_page_excerpt();
            let label = if excerpt.is_empty() {
                format!(
                    "{} · {}",
                    self.reader.chapter_title,
                    i18n::format(
                        "suite.list.jump_page_fmt",
                        &[("page", (self.reader.page_index() + 1).to_string())],
                    )
                )
            } else {
                excerpt
            };
            let bm = Bookmark {
                id: format!(
                    "bm-{}-{}-{}",
                    self.reader.book_id, self.reader.chapter_index, cur_char
                ),
                book_id: self.reader.book_id.clone(),
                chapter_index: self.reader.chapter_index,
                char_offset: cur_char,
                label,
                created_at: Utc::now().timestamp(),
            };
            let _ = self.store.save_bookmark(&bm);
            self.toast = Some(i18n::text("bookmark_added"));
        }
        self.reader.bookmarks = load_bounded_bookmarks(&self.store, &self.reader.book_id, 64);
        self.sync_unified_bookmarks();
    }

    /// Initiate a real WeRead QR login flow (`LoginFlow::begin` + background
    /// polling) when online, or render an offline skills QR fallback when
    /// disconnected or in demo mode.
    pub fn begin_qr_login(&mut self) {
        self.auth_need_otp = false;
        self.auth_otp_digits.clear();
        self.auth_otp_submitting = false;
        self.auth_qr_uid.clear();
        if self.offline || self.demo_mode {
            self.auth_qr_generation = self.auth_qr_generation.saturating_add(1);
            self.auth_qr_payload = SKILLS_FALLBACK_QR_URL.to_owned();
            self.auth_qr_image =
                build_qr_image(&self.auth_qr_payload, 6, self.auth_qr_generation);
            self.auth_status = i18n::text("offline_banner");
            return;
        }
        self.auth_status = i18n::text("login_connecting");
        self.auth_qr_generation = self.backend.start_qr_login();
    }

    /// Reload Notes, Statistics, and Settings data using single-shot batch
    /// SQLite queries (`list_all_annotations` + `list_all_bookmarks`) instead
    /// of per-book N+1 loops.
    pub fn reload_auxiliary_data(&mut self) {
        let books = self.store.books().unwrap_or_default();
        let sessions = self
            .store
            .sessions(0, Utc::now().timestamp() + 86_400)
            .unwrap_or_default();

        let title_by_id: HashMap<&str, &str> = books
            .iter()
            .filter(|b| !b.id.starts_with("article:"))
            .map(|b| (b.id.as_str(), b.title.as_str()))
            .collect();

        let all_annotations = self.store.list_all_annotations(512).unwrap_or_default();
        let all_bookmarks = self.store.list_all_bookmarks(512).unwrap_or_default();

        let mut all_notes = Vec::with_capacity(all_annotations.len() + all_bookmarks.len());
        for ann in &all_annotations {
            let book_title = title_by_id
                .get(ann.book_id.as_str())
                .copied()
                .unwrap_or(ann.book_id.as_str());
            all_notes.push(NoteEntry {
                book_id: ann.book_id.clone(),
                book_title: book_title.to_owned(),
                chapter_index: ann.chapter_index,
                location: i18n::format(
                    "note_label",
                    &[("index", (ann.chapter_index + 1).to_string())],
                ),
                excerpt: if ann.note.is_empty() {
                    ann.quote.clone()
                } else {
                    ann.note.clone()
                },
            });
        }
        for bm in all_bookmarks {
            let book_title = title_by_id
                .get(bm.book_id.as_str())
                .copied()
                .unwrap_or(bm.book_id.as_str())
                .to_owned();
            all_notes.push(NoteEntry {
                book_id: bm.book_id,
                book_title,
                chapter_index: bm.chapter_index,
                location: i18n::format(
                    "bookmark_label",
                    &[("index", (bm.chapter_index + 1).to_string())],
                ),
                excerpt: if bm.label.is_empty() {
                    format!("#{}", bm.char_offset)
                } else {
                    bm.label
                },
            });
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
            if let Ok(imported) = importer::import_file(&path)
                && self.store.upsert_book(&imported.book).is_ok()
            {
                let _ = self
                    .store
                    .replace_catalog(&imported.book.id, &imported.chapters);
                imported_count += 1;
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

    /// Enter sleep cover mode directly (used by `EventLoopCore::with_sleep_cover_hook`),
    /// pausing the active reading timer and flushing any dirty reading progress
    /// and EMR ink annotations before sleep.
    pub fn enter_sleep_cover(&mut self) {
        let now = Instant::now();
        self.reader.pause_reading_session(now);
        if self.reader.controller.request_lifecycle_flush().is_some()
            || self.reader.ink_store.is_dirty()
            || self.reader.active_reading_elapsed_secs(now)
                > self.reader.last_reported_elapsed_secs
        {
            self.flush_reader_progress_at(now);
        }
        if self.screen != Screen::SleepCover {
            self.prev_screen_before_sleep = self.screen;
            self.screen = Screen::SleepCover;
        }
    }

    /// Leave sleep cover mode and restore the previous active screen.
    pub fn exit_sleep_cover(&mut self) {
        if self.screen == Screen::SleepCover {
            self.screen = self.prev_screen_before_sleep;
            if self.screen == Screen::Reader {
                self.reader.resume_reading_session(Instant::now());
            }
        }
    }

    fn handle_unified_reader_action(
        &mut self,
        reader_action: ReaderAction,
        theme: &ThemeMetrics,
        ctx: &mut AppContext<Action>,
    ) {
        let scene = self.reader.build_page_scene();
        let now = Instant::now();
        let res = self
            .reader
            .unified
            .apply_action(reader_action.clone(), scene.as_ref(), now);

        // Persist any C8 soft-deleted bookmarks finalized when leaving Bookmarks / closing drawer.
        if !res.committed_deleted_bookmarks.is_empty() {
            for removed in &res.committed_deleted_bookmarks {
                if let Some(bm) = self.reader.bookmarks.iter().find(|b| {
                    b.chapter_index as usize == removed.chapter_index
                        && b.char_offset as usize == removed.byte_offset
                }) {
                    let _ = self.store.delete_bookmark(&bm.id);
                }
            }
            self.reader.bookmarks = load_bounded_bookmarks(&self.store, &self.reader.book_id, 64);
            self.sync_unified_bookmarks();
        }

        // Enrich lightbox caption with the HTML illustration caption when available.
        if let ReaderAction::OpenInlineImage(idx) = reader_action
            && let Some(caption) = self.reader.inline_image_caption_on_current_page(idx)
            && let Some(lb) = self.reader.unified.lightbox_mut()
        {
            lb.caption = Some(caption);
        }

        let delta = res.display_delta;
        if delta.full_refresh_requested {
            self.reader.chrome_visible = false;
            self.reader.sub_panel = ReaderSubPanel::None;
            self.reader.sync_unified_controller();
            ctx.request_refresh(RefreshIntent::CleanFlash);
            return;
        }
        if delta.dark_mode.is_some() {
            ctx.dispatch(Action::ToggleDarkMode);
            return;
        }
        if let (Some(b), Some(w)) = (delta.frontlight_brightness, delta.frontlight_warmth) {
            ctx.dispatch(Action::ApplyFrontlightPreset(b, w));
            return;
        }
        if let Some(b) = delta.frontlight_brightness {
            ctx.dispatch(Action::SetBrightness(b));
            return;
        }
        if let Some(w) = delta.frontlight_warmth {
            ctx.dispatch(Action::SetWarmth(w));
            return;
        }
        if let Some(preset) = delta.refresh_preset {
            ctx.dispatch(Action::SetRefreshPreset(preset));
            return;
        }
        if let Some(every) = delta.full_refresh_every {
            ctx.dispatch(Action::SetFullRefreshCadence(every));
            return;
        }

        match reader_action {
            ReaderAction::OpenInBookSearch => {
                self.reader.chrome_visible = false;
                self.reader.sub_panel = ReaderSubPanel::None;
                self.reader.in_book_search_open = true;
                if self.reader.in_book_search_input.placeholder().is_empty() {
                    self.reader.in_book_search_input =
                        TextInputState::new(i18n::text_ref("weread_in_book_search_placeholder"));
                }
                self.reader.sync_unified_controller();
                let label = i18n::text("weread_in_book_search_title");
                self.reader.in_book_search_input.open_ime(
                    &mut self.ime,
                    ImeTarget::InBookSearch,
                    &label,
                    false,
                );
                ctx.request_refresh(RefreshIntent::UiNormal);
                return;
            }
            ReaderAction::ToggleFontPicker => {
                self.ensure_fonts_discovered();
                ctx.request_refresh(res.refresh_intent);
                return;
            }
            ReaderAction::OpenDrawer(tab) => {
                self.reader.chrome_visible = true;
                self.reader.sub_panel = match tab {
                    ReaderDrawerTab::Toc | ReaderDrawerTab::Bookmarks => ReaderSubPanel::Toc,
                    ReaderDrawerTab::Custom => ReaderSubPanel::Notes,
                };
                ctx.request_refresh(res.refresh_intent);
                return;
            }
            ReaderAction::CloseDrawer => {
                self.reader.chrome_visible = false;
                self.reader.sub_panel = ReaderSubPanel::None;
                ctx.request_refresh(res.refresh_intent);
                return;
            }
            ReaderAction::CloseChrome => {
                self.reader.chrome_visible = false;
                self.reader.sub_panel = ReaderSubPanel::None;
                ctx.request_refresh(res.refresh_intent);
                return;
            }
            ReaderAction::TocPageStep(_) => {
                self.reader.toc_page = self.reader.unified.panel.toc_page;
                ctx.request_refresh(res.refresh_intent);
                return;
            }
            ReaderAction::NextPage => {
                ctx.dispatch(Action::ReaderNextPage { swipe: None });
                return;
            }
            ReaderAction::PrevPage => {
                ctx.dispatch(Action::ReaderPrevPage { swipe: None });
                return;
            }
            ReaderAction::ToggleBookmark => {
                self.toggle_current_bookmark();
                ctx.request_refresh(res.refresh_intent);
                return;
            }
            ReaderAction::RemoveBookmark(_) | ReaderAction::RestoreBookmark(_) => {
                // C8: soft-deleted/restored in place inside `ReaderController`; persisted on drawer close / tab leave.
                ctx.request_refresh(res.refresh_intent);
                return;
            }
            ReaderAction::SetFontChoice(choice) => {
                if let ControlProfile::Text(txt) = &mut self.reader.unified.panel.profile {
                    txt.font_choice = choice.clone();
                }
                let family = match choice {
                    FontChoice::Heiti | FontChoice::SystemSans => FontFamily::Sans,
                    _ => FontFamily::Serif,
                };
                ctx.dispatch(Action::ReaderSetFontFamily(family));
                return;
            }
            ReaderAction::SetFontSize(px) => {
                ctx.dispatch(Action::ReaderSetFontSize(px));
                return;
            }
            ReaderAction::StepFontSize(delta) => {
                let next = (i32::from(self.reader.font_size_px) + i32::from(delta)).clamp(14, 48);
                ctx.dispatch(Action::ReaderSetFontSize(next as u16));
                return;
            }
            ReaderAction::SetLineHeightTenths(tenths) => {
                ctx.dispatch(Action::ReaderSetLineHeight(tenths));
                return;
            }
            ReaderAction::StepLineHeight(tenths) => {
                let next =
                    (i32::from(self.reader.line_height_tenths) + i32::from(tenths)).clamp(12, 24);
                ctx.dispatch(Action::ReaderSetLineHeight(next as u16));
                return;
            }
            ReaderAction::SetMargins(margins) => {
                ctx.dispatch(Action::ReaderSetMargin(margins.left));
                return;
            }
            ReaderAction::ToggleCjkSqueeze => {
                ctx.dispatch(Action::ReaderTogglePrintTypography);
                return;
            }
            ReaderAction::ToggleEmrInk => {
                if !theme.profile.is_scribe()
                    && let ControlProfile::Text(txt) = &mut self.reader.unified.panel.profile
                {
                    txt.emr_ink_enabled = false;
                }
                ctx.request_refresh(res.refresh_intent);
                return;
            }
            ReaderAction::UndoInkStroke => {
                if let Some(page_key) = self.reader.current_annotation_key() {
                    self.reader.ink_store.undo_last_stroke(&page_key);
                }
                ctx.request_refresh(res.refresh_intent);
                return;
            }
            ReaderAction::ClearPageInk => {
                if let Some(page_key) = self.reader.current_annotation_key() {
                    self.reader.ink_store.clear_page(&page_key);
                }
                ctx.request_refresh(res.refresh_intent);
                return;
            }
            ReaderAction::ToggleRotate180 => {
                ctx.request_refresh(RefreshIntent::CleanFlash);
                return;
            }
            ReaderAction::ImportFont => {
                ctx.dispatch(Action::RefreshDiscoveredFonts);
                return;
            }
            ReaderAction::SetTextAlignment(_)
            | ReaderAction::SetTextOrientation(_)
            | ReaderAction::SetChineseScript(_) => {
                if res.layout_invalidated {
                    self.reader.clear_prelayout_cache();
                    let measurer = self.active_measurer();
                    let _ = self.reader.repaginate(theme, measurer, None);
                    self.enqueue_neighbor_chapters(theme);
                }
                ctx.request_refresh(res.refresh_intent);
                return;
            }
            _ => {}
        }

        // Handle external navigation requests emitted by `ReaderController`.
        if let Some(nav) = res.navigation {
            match nav {
                NavigationRequest::ExitReader => {
                    ctx.dispatch(Action::BackToLibrary);
                    return;
                }
                NavigationRequest::LoadChapter {
                    chapter_index,
                    start_at_end,
                } => {
                    self.reader.chrome_visible = false;
                    self.reader.sub_panel = ReaderSubPanel::None;
                    self.flush_reader_progress_and_cancel_timer(ctx);
                    self.load_reader_chapter(chapter_index as u32, 0, start_at_end, theme);
                    self.flush_reader_progress_local();
                    ctx.request_refresh(res.refresh_intent);
                    return;
                }
                NavigationRequest::JumpToBookmark(bm) => {
                    self.reader.chrome_visible = false;
                    self.reader.sub_panel = ReaderSubPanel::None;
                    self.flush_reader_progress_and_cancel_timer(ctx);
                    let char_offset = bm.byte_offset.min(u32::MAX as usize) as u32;
                    self.load_reader_chapter(bm.chapter_index as u32, char_offset, false, theme);
                    self.flush_reader_progress_local();
                    ctx.request_refresh(res.refresh_intent);
                    return;
                }
                NavigationRequest::ScrubToPercent(pct) => {
                    let count = self.reader.page_count();
                    if count > 1 {
                        let target = ((usize::from(pct.min(100)) * (count - 1) + 50) / 100)
                            .min(count - 1);
                        let _ = self.reader.controller.jump_to_page(target, now);
                        self.reader.sync_unified_controller();
                        self.schedule_or_flush_after_turn(ctx);
                    }
                    ctx.request_refresh(res.refresh_intent);
                    return;
                }
            }
        }

        // Handle WeRead Thoughts App Tab actions (`ReaderAction::AppAction`).
        if let Some(app_act) = res.extension_triggered {
            match app_act.as_str() {
                "sync_chapter" => {
                    ctx.dispatch(Action::SyncChapterSocial);
                    self.toast = Some(i18n::text("syncing"));
                    ctx.request_refresh(RefreshIntent::UiNormal);
                    return;
                }
                "toggle_popular" => {
                    self.reader.show_popular_thoughts = !self.reader.show_popular_thoughts;
                    self.reader.refresh_annotation_spans(theme);
                    ctx.request_refresh(RefreshIntent::UiNormal);
                    return;
                }
                "toggle_mine" => {
                    self.reader.show_my_highlights = !self.reader.show_my_highlights;
                    self.reader.refresh_annotation_spans(theme);
                    ctx.request_refresh(RefreshIntent::UiNormal);
                    return;
                }
                "open_chapter_thoughts" => {
                    self.reader.chrome_visible = true;
                    self.reader.sub_panel = ReaderSubPanel::Notes;
                    self.reader.notes_page = 0;
                    self.reader.sync_unified_controller();
                    ctx.request_refresh(RefreshIntent::UiNormal);
                    return;
                }
                "open_book_notes" => {
                    self.flush_reader_progress_and_cancel_timer(ctx);
                    self.reader.chrome_visible = false;
                    self.reader.sub_panel = ReaderSubPanel::None;
                    self.reader.sync_unified_controller();
                    self.aux_tab = AuxTab::Notes;
                    self.reload_auxiliary_data();
                    self.screen = Screen::Auxiliary;
                    ctx.request_refresh(RefreshIntent::UiNormal);
                    return;
                }
                _ => {}
            }
        }

        self.reader.chrome_visible = self.reader.unified.chrome_visible();
        self.reader.sub_panel = if self.reader.chrome_visible {
            match self.reader.unified.panel.drawer {
                ReaderDrawerState::Open(ReaderDrawerTab::Toc | ReaderDrawerTab::Bookmarks) => {
                    ReaderSubPanel::Toc
                }
                ReaderDrawerState::Open(ReaderDrawerTab::Custom) => ReaderSubPanel::Notes,
                ReaderDrawerState::Closed => {
                    ReaderSubPanel::from_reader_panel_tab(self.reader.unified.panel.active_tab)
                }
            }
        } else {
            ReaderSubPanel::None
        };
        ctx.request_refresh(res.refresh_intent);
    }
}

fn tap_zone_preset_to_str(preset: TapZonePreset) -> &'static str {
    match preset {
        TapZonePreset::StandardThreeZone => "default",
        TapZonePreset::AsymmetricRightHanded => "right_asym",
        TapZonePreset::FullScreenAdvance => "full_next",
        TapZonePreset::LShaped => "l_shaped",
        TapZonePreset::SwipeOnly => "swipe",
    }
}

fn tap_zone_preset_from_str(value: &str) -> TapZonePreset {
    match value {
        "right_asym" => TapZonePreset::AsymmetricRightHanded,
        "full_next" => TapZonePreset::FullScreenAdvance,
        "l_shaped" => TapZonePreset::LShaped,
        "swipe" => TapZonePreset::SwipeOnly,
        _ => TapZonePreset::StandardThreeZone,
    }
}

fn load_discovered_fonts(shared_root: &Path) -> Vec<ReaderFontEntry> {
    discover_kindle_fonts(shared_root, &[])
        .into_iter()
        .map(|f| ReaderFontEntry {
            id: f.id,
            display_name: f.display_name,
            source: match f.source {
                FontSourceKind::BuiltIn => ReaderFontSource::BuiltIn,
                FontSourceKind::System => ReaderFontSource::System,
                FontSourceKind::Downloaded => ReaderFontSource::Downloaded,
                FontSourceKind::Imported => ReaderFontSource::Imported,
            },
        })
        .collect()
}

fn load_bounded_annotations(store: &Store, book_id: &str, max_rows: usize) -> Vec<Annotation> {
    store
        .list_book_annotations(book_id, max_rows)
        .unwrap_or_default()
}

fn load_bounded_bookmarks(store: &Store, book_id: &str, max_rows: usize) -> Vec<Bookmark> {
    store
        .list_book_bookmarks(book_id, max_rows)
        .unwrap_or_default()
}

pub(super) fn scan_import_candidates(imports_dir: &Path) -> Vec<PathBuf> {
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
        self.status_snapshot = self.status_provider.snapshot(Instant::now());
        self.toast = None;

        match action {
            Action::SelectNavTab(tab) => {
                if self.screen == Screen::Reader {
                    self.flush_reader_progress_and_cancel_timer(ctx);
                }
                if self.screen == Screen::Auth {
                    self.backend.cancel_qr_login();
                }
                self.backend.cancel_navigation_tasks();
                self.show_sort_popover = false;
                self.shelf_filter_overflow_open = false;
                self.shelf_jump_open = false;
                self.search_jump_open = false;
                self.detail_jump_open = false;
                self.show_tap_zones_dialog = false;
                self.show_clear_cache_dialog = false;
                self.show_logout_dialog = false;
                self.show_exit_dialog = false;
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
                    NavTab::Settings => {
                        self.ensure_fonts_discovered();
                        self.reload_auxiliary_data();
                        self.settings_active_group = theme.scribe.then_some(
                            self.settings_active_group.unwrap_or(0),
                        );
                        self.screen = Screen::Settings;
                    }
                }
                ctx.request_refresh(if self.preferences.flash_on_navigation {
                    RefreshIntent::UiNormal
                } else {
                    RefreshIntent::Auto
                });
            }
            Action::BackToLibrary => {
                if self.screen == Screen::Reader {
                    self.flush_reader_progress_and_cancel_timer(ctx);
                }
                if self.screen == Screen::Auth {
                    self.backend.cancel_qr_login();
                }
                self.backend.cancel_navigation_tasks();
                self.show_sort_popover = false;
                self.ime.close();
                self.search_input.set_focused(false);
                self.reader.chrome_visible = false;
                self.reader.sub_panel = ReaderSubPanel::None;
                self.reader.sync_unified_controller();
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
                if self.screen == Screen::Reader {
                    self.flush_reader_progress_and_cancel_timer(ctx);
                }
                self.show_sort_popover = false;
                self.begin_qr_login();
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
                self.ensure_fonts_discovered();
                if self.recent_queries.is_empty() {
                    self.recent_queries = self.store.recent_queries(6).unwrap_or_default();
                }
                let loaded = self.warm_visible_covers();
                if !self.offline && !self.demo_mode && self.backend.is_authenticated() {
                    self.backend.sync_shelf();
                }
                if loaded > 0 {
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::EnterSleepCover => {
                self.show_sort_popover = false;
                self.flush_reader_progress_and_cancel_timer(ctx);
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
                self.shelf_filter_overflow_open = false;
                self.shelf_jump_open = false;
                let _ = self.warm_visible_covers();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetLibrarySort(sort) => {
                self.library_sort = sort;
                self.library_page = 0;
                self.show_sort_popover = false;
                let _ = self.warm_visible_covers();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ToggleSortPopover => {
                self.show_sort_popover = !self.show_sort_popover;
                self.shelf_filter_overflow_open = false;
                self.shelf_jump_open = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ToggleShelfShowProgress => {
                self.shelf_show_progress = !self.shelf_show_progress;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ToggleShelfShowBadge => {
                self.shelf_show_badge = !self.shelf_show_badge;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ToggleShelfFilterOverflow => {
                self.shelf_filter_overflow_open = !self.shelf_filter_overflow_open;
                self.show_sort_popover = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ToggleShelfJump => {
                self.shelf_jump_open = !self.shelf_jump_open;
                self.shelf_jump_group = self.library_page / 10;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetShelfJumpGroup(group) => {
                self.shelf_jump_group = group;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            Action::SetLibraryPage(page) => {
                ctx.cancel_timer(TIMER_ID_COVER_REFRESH);
                self.library_page = page;
                self.show_sort_popover = false;
                self.shelf_jump_open = false;
                let _ = self.warm_visible_covers();
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            Action::FlushCoverRefresh => {
                if self.screen == Screen::Library {
                    ctx.request_refresh(RefreshIntent::FastUi);
                }
            }
            Action::SyncBookshelf => {
                self.show_sort_popover = false;
                if self.offline || self.demo_mode {
                    self.toast = Some(i18n::text("offline_banner"));
                } else if !self.backend.is_authenticated() {
                    self.toast = Some(i18n::text("web_login_required"));
                } else {
                    self.backend.sync_shelf();
                    self.toast = Some(i18n::text("syncing"));
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::FocusSearchInput => {
                if self.screen != Screen::Bookstore {
                    self.screen = Screen::Bookstore;
                    self.run_search();
                }
                let label = i18n::text("search");
                self.search_input
                    .open_ime(&mut self.ime, ImeTarget::Search, &label, false);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ClearSearchInput => {
                self.search_input.clear();
                self.ime.input.clear();
                self.run_search();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ClearRecentQueries => {
                let _ = self.store.clear_recent_queries();
                self.recent_queries.clear();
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
                self.search_jump_open = false;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            Action::ToggleSearchJump => {
                self.search_jump_open = !self.search_jump_open;
                self.search_jump_group = self.search_page / 10;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetSearchJumpGroup(group) => {
                self.search_jump_group = group;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            Action::Keyboard(kb_action) => {
                let dict = self.dictionary();
                let is_in_book = self.ime.active_target == Some(ImeTarget::InBookSearch);
                let outcome = if is_in_book {
                    self.reader
                        .in_book_search_input
                        .apply_ime_action(&mut self.ime, dict, &kb_action)
                } else {
                    self.search_input
                        .apply_ime_action(&mut self.ime, dict, &kb_action)
                };
                let refresh = match outcome {
                    KeyboardOutcome::Changed => {
                        if is_in_book {
                            self.run_in_book_search();
                        } else {
                            self.run_search();
                        }
                        RefreshIntent::FastUi
                    }
                    KeyboardOutcome::Submitted(_, _) => {
                        if is_in_book {
                            self.run_in_book_search();
                        } else {
                            self.run_search();
                        }
                        RefreshIntent::UiNormal
                    }
                    KeyboardOutcome::Closed | KeyboardOutcome::Ignored => RefreshIntent::UiNormal,
                    KeyboardOutcome::Rejected => {
                        self.toast = Some(i18n::text("input_limit_reached"));
                        RefreshIntent::UiNormal
                    }
                };
                ctx.request_refresh(refresh);
            }
            Action::ToggleDetailShelf => {
                if let Some(ref mut book) = self.detail_book {
                    book.on_shelf = !book.on_shelf;
                    let _ = self.store.set_on_shelf(&book.id, book.on_shelf);
                    self.toast = Some(if book.on_shelf {
                        i18n::text("on_shelf")
                    } else {
                        i18n::text("remove")
                    });
                    self.reload_library();
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetDetailFilter(filter) => {
                self.detail_filter = filter;
                self.detail_page = 0;
                self.detail_jump_open = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ToggleDetailSort => {
                self.detail_sort_asc = !self.detail_sort_asc;
                self.detail_page = 0;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetDetailPage(page) => {
                self.detail_page = page;
                self.detail_jump_open = false;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            Action::ToggleDetailJump => {
                self.detail_jump_open = !self.detail_jump_open;
                self.detail_jump_group = self.detail_page / 10;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetDetailJumpGroup(group) => {
                self.detail_jump_group = group;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            Action::ToggleDetailSynopsisModal => {
                self.detail_synopsis_open = !self.detail_synopsis_open;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::DeleteDetailBookmark(bm_id) => {
                let _ = self.store.delete_bookmark(&bm_id);
                if let Some(ref b) = self.detail_book {
                    self.detail_bookmarks = load_bounded_bookmarks(&self.store, &b.id, 64);
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SelectSettingsGroup(idx) => {
                self.settings_active_group = Some(idx);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::CloseSettingsGroup => {
                self.settings_active_group = None;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SelectRefreshPresetIndex(idx) => {
                ctx.dispatch(Action::SetRefreshPreset(index_to_refresh_preset(idx)));
            }
            Action::SelectFullRefreshIndex(idx) => {
                let cadence = FULL_REFRESH_INTERVALS.get(idx).copied().unwrap_or(6);
                ctx.dispatch(Action::SetFullRefreshCadence(cadence));
            }
            Action::TogglePortrait180 => {
                self.reader.unified.panel.display.toggle_portrait_180();
                ctx.request_refresh(RefreshIntent::CleanFlash);
            }
            Action::OpenTapZonesDialog => {
                self.show_tap_zones_dialog = true;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SelectTapZonePreset(preset) => {
                self.tap_zone_preset = preset;
                self.reader.controller.set_tap_zone_preset(preset);
                self.reader.unified.set_tap_zone_preset(preset);
                self.preferences.reader.tap_mode = tap_zone_preset_to_str(preset).to_owned();
                self.save_preferences();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::RefreshDiscoveredFonts => {
                self.discovered_fonts = load_discovered_fonts(&self.shared_store_root);
                self.fonts_discovered = true;
                self.toast = Some(i18n::format(
                    "weread_fonts_refreshed_toast_fmt",
                    &[("count", self.discovered_fonts.len().to_string())],
                ));
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::OpenClearCacheDialog => {
                self.show_clear_cache_dialog = true;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ConfirmClearCache => {
                self.show_clear_cache_dialog = false;
                let _ = self.store.clear_cached_bodies();
                let _ = fs::remove_dir_all(self.data_dir.join("chapter-html"));
                let _ = fs::remove_dir_all(self.data_dir.join("covers"));
                self.covers = CoverCache::for_device(theme.scribe);
                self.reader.clear_prelayout_cache();
                self.reader.preparsed_neighbors.clear();
                self.reload_library();
                self.reload_auxiliary_data();
                self.toast = Some(i18n::text("weread_cache_cleared_toast"));
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::OpenLogoutDialog => {
                self.show_logout_dialog = true;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::OpenExitDialog => {
                self.show_exit_dialog = true;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::CloseSettingsDialogs => {
                self.show_tap_zones_dialog = false;
                self.show_clear_cache_dialog = false;
                self.show_logout_dialog = false;
                self.show_exit_dialog = false;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::Reader(reader_action) => {
                self.handle_unified_reader_action(reader_action, &theme, ctx);
            }
            Action::ReaderNextPage { swipe } => {
                self.reader.chrome_visible = false;
                self.reader.sub_panel = ReaderSubPanel::None;
                match self.reader.turn_next(swipe) {
                    PageTurnOutcome::PageChanged { intent, .. } => {
                        self.schedule_or_flush_after_turn(ctx);
                        ctx.request_refresh(intent);
                    }
                    PageTurnOutcome::NeedNextChapter => {
                        let next_chapter = self.reader.chapter_index.saturating_add(1);
                        if (next_chapter as usize) < self.reader.chapters.len() {
                            self.flush_reader_progress_and_cancel_timer(ctx);
                            self.load_reader_chapter(next_chapter, 0, false, &theme);
                            self.flush_reader_progress_local();
                            ctx.request_refresh(RefreshIntent::PageTurn { swipe });
                        } else {
                            self.toast = Some(i18n::text("end_of_book"));
                            ctx.request_refresh(RefreshIntent::UiNormal);
                        }
                    }
                    PageTurnOutcome::Stayed | PageTurnOutcome::NeedPreviousChapter => {
                        self.toast = Some(i18n::text("end_of_book"));
                        ctx.request_refresh(RefreshIntent::UiNormal);
                    }
                }
            }
            Action::ReaderPrevPage { swipe } => {
                self.reader.chrome_visible = false;
                self.reader.sub_panel = ReaderSubPanel::None;
                match self.reader.turn_prev(swipe) {
                    PageTurnOutcome::PageChanged { intent, .. } => {
                        self.schedule_or_flush_after_turn(ctx);
                        ctx.request_refresh(intent);
                    }
                    PageTurnOutcome::NeedPreviousChapter => {
                        if self.reader.chapter_index > 0 {
                            let prev_chapter = self.reader.chapter_index - 1;
                            self.flush_reader_progress_and_cancel_timer(ctx);
                            self.load_reader_chapter(prev_chapter, 0, true, &theme);
                            self.flush_reader_progress_local();
                            ctx.request_refresh(RefreshIntent::PageTurn { swipe });
                        } else {
                            self.toast = Some(i18n::text("start_of_book"));
                            ctx.request_refresh(RefreshIntent::UiNormal);
                        }
                    }
                    PageTurnOutcome::Stayed | PageTurnOutcome::NeedNextChapter => {
                        self.toast = Some(i18n::text("start_of_book"));
                        ctx.request_refresh(RefreshIntent::UiNormal);
                    }
                }
            }
            Action::FlushReadingProgress => {
                self.flush_reader_progress_local();
            }
            Action::ReaderToggleChrome => {
                if self.reader.sub_panel != ReaderSubPanel::None {
                    self.reader.sub_panel = ReaderSubPanel::None;
                } else {
                    self.reader.chrome_visible = !self.reader.chrome_visible;
                }
                self.reader.sync_unified_controller();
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
                self.reader.sync_unified_controller();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderSetThoughtsFilter(filter) => {
                self.reader.thoughts_filter = filter;
                self.reader.notes_page = 0;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderCloseThoughtModal => {
                self.reader.active_thought_modal = None;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderOpenThoughtsDrawerFromModal => {
                self.reader.active_thought_modal = None;
                self.reader.chrome_visible = true;
                self.reader.sub_panel = ReaderSubPanel::Notes;
                self.reader.notes_page = 0;
                self.reader.sync_unified_controller();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderCloseInBookSearch => {
                self.reader.in_book_search_open = false;
                self.ime.close();
                self.reader.in_book_search_input.set_focused(false);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderFocusInBookSearch => {
                let label = i18n::text("weread_in_book_search_title");
                self.reader.in_book_search_input.open_ime(
                    &mut self.ime,
                    ImeTarget::InBookSearch,
                    &label,
                    false,
                );
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderClearInBookSearch => {
                self.reader.in_book_search_input.clear();
                self.ime.input.clear();
                self.reader.in_book_search_hits.clear();
                self.reader.in_book_search_page = 0;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderExecuteInBookSearch => {
                self.ime.close();
                self.reader.in_book_search_input.set_focused(false);
                self.run_in_book_search();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderInBookSearchPage(page) => {
                self.reader.in_book_search_page = page;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            Action::ReaderJumpInBookHit {
                chapter_index,
                byte_offset,
            } => {
                self.reader.in_book_search_open = false;
                self.ime.close();
                self.reader.in_book_search_input.set_focused(false);
                self.reader.chrome_visible = false;
                self.reader.sub_panel = ReaderSubPanel::None;
                self.flush_reader_progress_and_cancel_timer(ctx);
                if chapter_index == self.reader.chapter_index {
                    let clamped = byte_offset.min(self.reader.source.len());
                    let mut b = clamped;
                    while b > 0 && !self.reader.source.is_char_boundary(b) {
                        b -= 1;
                    }
                    let char_off = self.reader.source[..b].chars().count() as u32;
                    self.load_reader_chapter(chapter_index, char_off, false, &theme);
                } else {
                    self.load_reader_chapter(chapter_index, 0, false, &theme);
                    let clamped = byte_offset.min(self.reader.source.len());
                    let mut b = clamped;
                    while b > 0 && !self.reader.source.is_char_boundary(b) {
                        b -= 1;
                    }
                    let char_off = self.reader.source[..b].chars().count() as u32;
                    if char_off > 0 {
                        self.load_reader_chapter(chapter_index, char_off, false, &theme);
                    }
                }
                self.flush_reader_progress_local();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderTocPage(page) => {
                self.reader.toc_page = page;
                self.reader.sync_unified_controller();
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            Action::ReaderNotesPage(page) => {
                self.reader.notes_page = page;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            Action::ReaderJumpChapter(chapter_index) => {
                self.reader.sub_panel = ReaderSubPanel::None;
                self.reader.chrome_visible = false;
                self.flush_reader_progress_and_cancel_timer(ctx);
                self.load_reader_chapter(chapter_index, 0, false, &theme);
                self.flush_reader_progress_local();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderJumpPosition {
                chapter_index,
                char_offset,
            } => {
                self.reader.sub_panel = ReaderSubPanel::None;
                self.reader.chrome_visible = false;
                self.flush_reader_progress_and_cancel_timer(ctx);
                self.load_reader_chapter(chapter_index, char_offset, false, &theme);
                self.flush_reader_progress_local();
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
                self.reader.clear_prelayout_cache();
                let measurer = self.active_measurer();
                let _ = self.reader.repaginate(&theme, measurer, None);
                self.enqueue_neighbor_chapters(&theme);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderSetFontSize(px) => {
                self.reader.font_size_px = px.clamp(14, 48);
                self.preferences.reader.font_size = u32::from(self.reader.font_size_px);
                self.save_preferences();
                self.reader.clear_prelayout_cache();
                let measurer = self.active_measurer();
                let _ = self.reader.repaginate(&theme, measurer, None);
                self.enqueue_neighbor_chapters(&theme);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderSetLineHeight(tenths) => {
                self.reader.line_height_tenths = tenths.clamp(12, 24);
                self.reader.clear_prelayout_cache();
                let measurer = self.active_measurer();
                let _ = self.reader.repaginate(&theme, measurer, None);
                self.enqueue_neighbor_chapters(&theme);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderSetMargin(margin) => {
                self.reader.horiz_margin_px = margin.clamp(16, 64);
                self.reader.clear_prelayout_cache();
                let measurer = self.active_measurer();
                let _ = self.reader.repaginate(&theme, measurer, None);
                self.enqueue_neighbor_chapters(&theme);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ReaderTogglePrintTypography => {
                self.reader.print_typography = !self.reader.print_typography;
                self.preferences.reader.print_typography = self.reader.print_typography;
                self.save_preferences();
                self.reader.clear_prelayout_cache();
                let measurer = self.active_measurer();
                let _ = self.reader.repaginate(&theme, measurer, None);
                self.flush_reader_progress_local();
                self.enqueue_neighbor_chapters(&theme);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetBrightness(level) => {
                let applied = self.frontlight.set_brightness(level);
                self.sync_reader_display_settings();
                ctx.set_frontlight(Some(applied), None);
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetWarmth(level) => {
                let applied = self.frontlight.set_warmth(level);
                self.sync_reader_display_settings();
                ctx.set_frontlight(None, Some(applied));
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ApplyFrontlightPreset(b, w) => {
                let applied_b = self.frontlight.set_brightness(b);
                let applied_w = self.frontlight.set_warmth(w);
                self.sync_reader_display_settings();
                ctx.set_frontlight(Some(applied_b), Some(applied_w));
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetRefreshPreset(preset) => {
                self.refresh_preset = preset;
                self.sync_reader_display_settings();
                ctx.set_refresh_policy(self.refresh_policy_config());
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetFullRefreshCadence(cadence) => {
                self.full_refresh_every = cadence.min(20);
                self.preferences.reader.refresh_interval = self.full_refresh_every;
                self.save_preferences();
                self.sync_reader_display_settings();
                ctx.set_refresh_policy(self.refresh_policy_config());
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ManualCleanFlash => {
                ctx.request_refresh(RefreshIntent::CleanFlash);
            }
            Action::RefreshQrCode => {
                self.begin_qr_login();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::AuthOtpDigit(ch) => {
                if self.auth_need_otp && ch.is_ascii_digit() && self.auth_otp_digits.len() < 4 {
                    self.auth_otp_digits.push(ch);
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::AuthOtpBackspace => {
                if self.auth_need_otp && self.auth_otp_digits.pop().is_some() {
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::AuthOtpClear => {
                if self.auth_need_otp && !self.auth_otp_digits.is_empty() {
                    self.auth_otp_digits.clear();
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::AuthOtpSubmit => {
                if self.auth_need_otp
                    && self.auth_otp_digits.len() == 4
                    && self.auth_otp_digits.bytes().all(|b| b.is_ascii_digit())
                    && !self.auth_qr_uid.is_empty()
                    && !self.auth_otp_submitting
                {
                    self.auth_otp_submitting = true;
                    self.auth_status = i18n::text("synchronizing");
                    self.backend.submit_qr_otp(
                        self.auth_qr_generation,
                        self.auth_qr_uid.clone(),
                        self.auth_otp_digits.clone(),
                    );
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::SignOut => {
                self.show_logout_dialog = false;
                if self.screen == Screen::Reader {
                    self.flush_reader_progress_and_cancel_timer(ctx);
                }
                let _ = self.backend.sign_out();
                let _ = self.store.invalidate_content_ownership(None);
                self.demo_mode = false;
                self.auth_need_otp = false;
                self.auth_otp_digits.clear();
                self.auth_otp_submitting = false;
                self.auth_qr_uid.clear();
                self.account_label = i18n::text("not_signed_in");
                self.toast = Some(i18n::text("weread_logout_toast"));
                self.reload_library();
                self.reload_auxiliary_data();
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SyncChapterSocial => {
                if !self.offline
                    && !self.demo_mode
                    && self.backend.is_authenticated()
                    && !self.reader.book_id.is_empty()
                {
                    let uid = self
                        .reader
                        .chapters
                        .iter()
                        .find(|c| c.index == self.reader.chapter_index)
                        .map(|c| c.id.clone())
                        .or_else(|| {
                            self.store
                                .chapter_uid(&self.reader.book_id, self.reader.chapter_index)
                                .ok()
                                .flatten()
                        })
                        .unwrap_or_default();
                    if !uid.is_empty() {
                        self.backend.sync_chapter_social(
                            self.reader.book_id.clone(),
                            self.reader.chapter_index,
                            uid,
                        );
                    }
                }
            }
            Action::SyncStatistics => {
                if !self.offline && !self.demo_mode && self.backend.is_authenticated() {
                    self.backend.sync_statistics();
                }
            }
            Action::EnableOfflineDemo => {
                self.backend.cancel_qr_login();
                self.demo_mode = true;
                let _ = demo::seed(&self.store);
                self.account_label = i18n::text("demo_account_offline");
                self.reload_library();
                self.reload_auxiliary_data();
                self.screen = Screen::Library;
                self.toast = Some(i18n::text("demo_notice"));
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::SetNotesPage(page) => {
                self.notes_page = page;
                ctx.request_refresh(RefreshIntent::FastUi);
            }
            Action::ToggleDarkMode => {
                self.preferences.dark_mode = !self.preferences.dark_mode;
                self.save_preferences();
                self.sync_reader_display_settings();
                ctx.set_dark_mode(self.preferences.dark_mode);
                self.toast = Some(if self.preferences.dark_mode {
                    i18n::text("dark_mode_on")
                } else {
                    i18n::text("dark_mode_off")
                });
                ctx.request_refresh(RefreshIntent::CleanFlash);
            }
            Action::TogglePreference(key) => {
                if self.preferences.apply_toggle(key) {
                    self.save_preferences();
                    if self.reader.print_typography != self.preferences.reader.print_typography {
                        self.reader.print_typography = self.preferences.reader.print_typography;
                        if !self.reader.source.is_empty() {
                            self.reader.clear_prelayout_cache();
                            let measurer = self.active_measurer();
                            let _ = self.reader.repaginate(&theme, measurer, None);
                            self.flush_reader_progress_local();
                        }
                    }
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::ImportLocalFiles => {
                if self.backend.has_proxy() {
                    self.backend.import_local_files();
                } else {
                    let count = self.import_local_files();
                    self.toast = Some(if count > 0 {
                        i18n::format("imported_count", &[("count", count.to_string())])
                    } else {
                        i18n::text("import_none")
                    });
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::ClearToast => {
                self.toast = None;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::Quit => {
                self.backend.cancel_qr_login();
                self.flush_reader_progress_and_cancel_timer(ctx);
                ctx.quit();
            }

            // Async backend completion handlers
            Action::BackendQrChallenge {
                generation,
                uid,
                confirm_url,
            } => {
                if generation == self.auth_qr_generation {
                    self.auth_qr_uid = uid;
                    self.auth_need_otp = false;
                    self.auth_otp_digits.clear();
                    self.auth_otp_submitting = false;
                    self.auth_qr_payload = confirm_url;
                    self.auth_qr_image =
                        build_qr_image(&self.auth_qr_payload, 6, generation);
                    self.auth_status = i18n::text("login_scan");
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::BackendQrNeedCode { generation, uid } => {
                if generation == self.auth_qr_generation {
                    self.auth_qr_uid = uid;
                    self.auth_need_otp = true;
                    self.auth_otp_submitting = false;
                    self.auth_status = i18n::text("login_code_hint");
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::BackendQrCodeMismatch { generation } => {
                if generation == self.auth_qr_generation {
                    self.auth_need_otp = true;
                    self.auth_otp_digits.clear();
                    self.auth_otp_submitting = false;
                    self.auth_status = i18n::text("login_code_mismatch");
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::BackendQrStatus { generation, status } => {
                if generation == self.auth_qr_generation {
                    self.auth_status = status;
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::BackendQrExpired { generation } => {
                if generation == self.auth_qr_generation {
                    self.auth_need_otp = false;
                    self.auth_otp_digits.clear();
                    self.auth_otp_submitting = false;
                    self.auth_status = i18n::text("login_expired");
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::BackendQrError {
                generation,
                message,
            } => {
                if generation == self.auth_qr_generation {
                    self.auth_otp_submitting = false;
                    self.auth_status = message;
                    if self.auth_qr_image.is_none() {
                        self.auth_qr_payload = SKILLS_FALLBACK_QR_URL.to_owned();
                        self.auth_qr_image =
                            build_qr_image(&self.auth_qr_payload, 6, generation.max(1));
                    }
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::BackendLoginSucceeded { account_label } => {
                self.account_label = account_label;
                self.demo_mode = false;
                self.auth_need_otp = false;
                self.auth_otp_digits.clear();
                self.auth_otp_submitting = false;
                self.auth_status = i18n::text("login_success");
                self.toast = Some(i18n::text("login_success"));
                self.reload_library();
                self.screen = Screen::Library;
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::BackendShelfSynced { book_count } => {
                self.reload_library();
                self.toast = Some(i18n::format(
                    "shelf_synced_count",
                    &[("count", book_count.to_string())],
                ));
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::BackendSearchResults { query, books } => {
                if self.search_input.text().trim() == query {
                    self.search_results = books;
                    self.search_page = 0;
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::BackendBookDetailReady { book_id } => {
                if self
                    .detail_book
                    .as_ref()
                    .is_some_and(|b| b.id == book_id)
                {
                    self.detail_book = self.store.book(&book_id).ok().flatten();
                    self.detail_position = self.store.position(&book_id).ok().flatten();
                    self.detail_chapters =
                        self.store.chapter_metadata(&book_id).unwrap_or_default();
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
                if self.screen == Screen::Reader && self.reader.book_id == book_id {
                    let chapters = self.store.chapter_metadata(&book_id).unwrap_or_default();
                    if !chapters.is_empty() && self.reader.chapters.is_empty() {
                        let book_title = self.reader.book_title.clone();
                        let saved_pos = self.store.position(&book_id).ok().flatten();
                        let target_chapter = if self.reader.chapter_index == 0
                            && self.reader.current_char_offset() == 0
                        {
                            saved_pos
                                .as_ref()
                                .map_or(self.reader.chapter_index, |p| p.chapter_index)
                        } else {
                            self.reader.chapter_index
                        };
                        let target_char = if self.reader.chapter_index == 0
                            && self.reader.current_char_offset() == 0
                        {
                            saved_pos.as_ref().map_or(0, |p| p.char_offset)
                        } else {
                            self.reader.current_char_offset()
                        };
                        let chapter_count = chapters.len().max(1);
                        self.reader.chapters = chapters;
                        self.reader.reset_for_book(&book_id, &book_title, chapter_count);
                        self.reader.controller.set_tap_zone_preset(self.tap_zone_preset);
                        self.reader.unified.set_tap_zone_preset(self.tap_zone_preset);
                        self.sync_reader_display_settings();
                        self.load_reader_chapter(target_chapter, target_char, false, &theme);
                        ctx.request_refresh(RefreshIntent::UiNormal);
                    }
                }
            }
            Action::BackendBookDetailFailed { book_id, message } => {
                self.toast = Some(message.clone());
                if self.screen == Screen::Reader
                    && self.reader.book_id == book_id
                    && self.reader.chapters.is_empty()
                {
                    let err_body = format!("{}\n\n{}", self.reader.chapter_title, message);
                    self.reader.set_chapter_content(None, &err_body, &theme);
                    let measurer = self.active_measurer();
                    let _ = self.reader.repaginate(&theme, measurer, Some(0));
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::BackendChapterReady {
                book_id,
                chapter_index,
            } => {
                if self.screen == Screen::Reader
                    && self.reader.book_id == book_id
                    && self.reader.chapter_index == chapter_index
                {
                    let cur_char = self.reader.current_char_offset();
                    self.load_reader_chapter(chapter_index, cur_char, false, &theme);
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::BackendChapterFailed {
                book_id,
                chapter_index,
                message,
            } => {
                self.toast = Some(message.clone());
                if self.screen == Screen::Reader
                    && self.reader.book_id == book_id
                    && self.reader.chapter_index == chapter_index
                {
                    let err_body = format!("{}\n\n{}", self.reader.chapter_title, message);
                    self.reader.set_chapter_content(None, &err_body, &theme);
                    let measurer = self.active_measurer();
                    let _ = self.reader.repaginate(&theme, measurer, Some(0));
                }
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::BackendInlineImageReady {
                book_id,
                chapter_index,
                image_id,
                image,
            } => {
                if self.reader.book_id == book_id && self.reader.chapter_index == chapter_index {
                    let measurer = self.active_measurer();
                    self.reader
                        .attach_inline_image_with_measurer(&image_id, image, measurer);
                    if self.screen == Screen::Reader {
                        ctx.request_refresh(RefreshIntent::UiNormal);
                    }
                }
            }
            Action::BackendNeighborParsed {
                book_id,
                chapter_index,
                content,
            } => {
                if self.reader.book_id == book_id {
                    let priority = if chapter_index == self.reader.chapter_index.saturating_add(1) {
                        PrelayoutPriority::NextChapter
                    } else {
                        PrelayoutPriority::PrevChapter
                    };
                    let has_images = !content.image_anchors.is_empty();
                    let text = Arc::clone(&content.source);
                    if self.reader.preparsed_neighbors.len() >= 4 {
                        self.reader.preparsed_neighbors.clear();
                    }
                    self.reader.preparsed_neighbors.insert(chapter_index, content);
                    if !has_images {
                        let measurer = self.active_measurer();
                        self.reader.enqueue_single_prelayout(
                            chapter_index,
                            text,
                            priority,
                            &theme,
                            measurer,
                        );
                    }
                }
            }
            Action::BackendAnnotationsSynced {
                book_id,
                chapter_index: _,
                count,
            } => {
                if self.reader.book_id == book_id {
                    self.reader.annotations = load_bounded_annotations(&self.store, &book_id, 64);
                    self.reader.refresh_annotation_spans(&theme);
                    if count > 0 && self.screen == Screen::Reader {
                        ctx.request_refresh(RefreshIntent::UiNormal);
                    }
                }
            }
            Action::BackendStatisticsSynced => {
                if self.screen == Screen::Auxiliary && self.aux_tab == AuxTab::Statistics {
                    self.reload_auxiliary_data();
                    ctx.request_refresh(RefreshIntent::UiNormal);
                }
            }
            Action::BackendCoverReady { book_id, image } => {
                let is_detail_match = self
                    .detail_book
                    .as_ref()
                    .is_some_and(|b| b.id == book_id);
                let is_shelf_visible = self.screen == Screen::Library
                    && self.is_book_visible_on_current_shelf_page(&book_id);
                self.covers.insert(book_id, image);
                match self.screen {
                    Screen::Library if is_shelf_visible => {
                        // Coalesce burst of arriving covers into a single non-flashing
                        // refresh so rapid shelf paging is never stalled by 15x GC16 frames.
                        ctx.schedule_timer(
                            TIMER_ID_COVER_REFRESH,
                            std::time::Duration::from_millis(80),
                            Action::FlushCoverRefresh,
                        );
                    }
                    Screen::Detail if is_detail_match => {
                        ctx.request_refresh(RefreshIntent::UiNormal);
                    }
                    Screen::SleepCover => {
                        ctx.request_refresh(RefreshIntent::UiNormal);
                    }
                    _ => {}
                }
            }
            Action::BackendCoverMissing { book_id } => {
                self.covers.mark_missing(book_id);
            }
            Action::BackendLocalImportDone { imported_count } => {
                self.reload_library();
                self.reload_auxiliary_data();
                self.toast = Some(if imported_count > 0 {
                    i18n::format("imported_count", &[("count", imported_count.to_string())])
                } else {
                    i18n::text("import_none")
                });
                ctx.request_refresh(RefreshIntent::UiNormal);
            }
            Action::BackendError { message } => {
                self.toast = Some(message);
                ctx.request_refresh(RefreshIntent::UiNormal);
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
                &self.status_snapshot,
                &self.discovered_fonts,
                &self.ime,
                self.dictionary(),
                self.toast.as_deref(),
            ),
            Screen::Auth => screens::render_auth_screen(ui, self),
            Screen::Auxiliary => screens::render_auxiliary_screen(ui, self),
            Screen::Settings => screens::render_settings_screen(ui, self),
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
            Screen::Library
                if !self.shelf_jump_open && !self.shelf_filter_overflow_open =>
            {
                if let Gesture::Swipe { direction, .. } = gesture {
                    let per_page = screens::library_page_size(&theme).max(1);
                    let total_pages = self.filtered_library_books().len().div_ceil(per_page).max(1);
                    let page = self.library_page.min(total_pages - 1);
                    match direction {
                        SwipeDirection::Left if page + 1 < total_pages => {
                            ctx.dispatch(Action::SetLibraryPage(page + 1));
                        }
                        SwipeDirection::Right if page > 0 => {
                            ctx.dispatch(Action::SetLibraryPage(page - 1));
                        }
                        _ => {}
                    }
                }
            }
            Screen::SleepCover => {
                if matches!(gesture, Gesture::Tap { .. }) {
                    ctx.dispatch(Action::ExitSleepCover);
                }
            }
            Screen::Reader => {
                if self.reader.in_book_search_open || self.reader.active_thought_modal.is_some() {
                    return;
                }
                // 1. Unified ImageLightbox pan / tap-to-close gestures.
                if self.reader.unified.lightbox().is_some() {
                    let scene = self.reader.build_page_scene();
                    if let Some(act) = self.reader.unified.map_gesture(
                        gesture,
                        theme.logical_width as f32,
                        theme.logical_height as f32,
                        scene.as_ref(),
                    ) {
                        ctx.dispatch(Action::Reader(act));
                    }
                    return;
                }
                // 2. Dismiss reader chrome on tap outside controls.
                if self.reader.chrome_visible && matches!(gesture, Gesture::Tap { .. }) {
                    ctx.dispatch(Action::ReaderToggleChrome);
                    return;
                }
                // 3. Pure immersive reading: inline illustration lightbox OR
                //    dashed-underline thought sentence modal (Decision D2=C).
                if !self.reader.chrome_visible
                    && let Gesture::Tap { x, y } = gesture
                    && let Some(PageScene::Composite(comp)) = self.reader.build_page_scene()
                {
                    let v_margin = i32::from(self.reader.typography.margins.top);
                    let h_margin = i32::from(self.reader.typography.margins.left);
                    if let Some(idx) = comp.hit_inline_image(x - h_margin, y - v_margin) {
                        ctx.dispatch(Action::Reader(ReaderAction::OpenInlineImage(idx)));
                        return;
                    }
                    if let Some((_, span)) = comp.hit_rich_span(x, y, h_margin, v_margin, true)
                        && let Some(ann) = self
                            .reader
                            .find_annotation_for_byte_range(span.byte_start, span.byte_end)
                    {
                        self.reader.active_thought_modal = Some(ActiveThoughtModal {
                            quote: ann.quote.clone(),
                            note: ann.note.clone(),
                            chapter_index: ann.chapter_index,
                            char_offset: ann.start,
                        });
                        ctx.request_refresh(RefreshIntent::UiNormal);
                        return;
                    }
                }
                match self.reader.controller.map_gesture(
                    gesture,
                    theme.logical_width as f32,
                    theme.logical_height as f32,
                ) {
                    ReaderGestureAction::NextPage { intent } => {
                        let swipe = match intent {
                            RefreshIntent::PageTurn { swipe } => swipe,
                            _ => None,
                        };
                        ctx.dispatch(Action::ReaderNextPage { swipe });
                    }
                    ReaderGestureAction::PreviousPage { intent } => {
                        let swipe = match intent {
                            RefreshIntent::PageTurn { swipe } => swipe,
                            _ => None,
                        };
                        ctx.dispatch(Action::ReaderPrevPage { swipe });
                    }
                    ReaderGestureAction::ToggleMenu => {
                        ctx.dispatch(Action::ReaderToggleChrome);
                    }
                    ReaderGestureAction::LongPress { .. } => {
                        ctx.dispatch(Action::ReaderToggleBookmark);
                    }
                    ReaderGestureAction::None => {}
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use kindle_book_kit::{AnnotationPageKey, InkAnnotationStore};
    use kindle_eink_ui::{
        AdmissionRejectReason, DisplayBackend, EinkRuntime, EventLoopCore, HeadlessBackend,
        LifecyclePhase, StylusPoint, StylusStroke, StylusTool, SurfaceClass, TouchEvent,
    };
    use kindle_hw::orientation::NativePortraitOrientation;
    use kindle_hw::supervisor_protocol::{LaunchMode, SnapshotEpdc, SnapshotPortrait};
    use kindle_hw::supervisor_sock::{IpcMessage, IpcMsgType, RecvOutcome, SupervisorSockEndpoint};
    use kindle_reader_kit::ReaderPanelTab;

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
        let backend =
            HeadlessBackend::new_for_profile(profile, kindle_eink_ui::Rotation::Deg0, false);
        let rt = EinkRuntime::new(app, backend, theme).with_fonts(fonts);
        (dir, rt)
    }

    #[test]
    fn shared_asset_store_loads_startup_font_via_mmap_and_skrifa() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = load_shared_fonts(dir.path());
        assert!(
            loaded.sans_path.is_some(),
            "expected StartupSansSC to install via SharedAssetStore"
        );
        let path = loaded.sans_path.as_ref().unwrap();
        assert!(path.is_file());
        assert!(loaded.sans_measurer.advance('A', 22.0) > 0.0);
        assert!(loaded.sans_measurer.advance('书', 22.0) > 0.0);
    }

    #[test]
    fn dual_device_all_seven_screens_pass_touch_target_and_du_binary_audits() {
        for profile in [DeviceProfile::Scribe, DeviceProfile::Paperwhite6] {
            let (dir, mut rt) = make_runtime(profile, false);

            // 1. Library screen (KS1 5x3 / KPW6 3x2).
            let p0 = rt.render_frame(RefreshIntent::Auto).unwrap();
            assert!(p0.flashing);
            rt.backend().assert_min_touch_targets(rt.arena());

            // Exercise filter tabs + sort popover.
            let _ = rt
                .dispatch(Action::SetLibraryFilter(LibraryFilter::Reading))
                .unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());
            let _ = rt.dispatch(Action::ToggleSortPopover).unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());
            let _ = rt
                .dispatch(Action::SetLibrarySort(ShelfSort::Title))
                .unwrap();
            let _ = rt
                .dispatch(Action::SetLibraryFilter(LibraryFilter::All))
                .unwrap();

            // 2. Bookstore / Search + Pinyin IME.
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
                .dispatch(Action::Keyboard(KeyboardAction::PickCandidate(
                    chosen.clone(),
                )))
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

            for panel in [
                ReaderSubPanel::Toc,
                ReaderSubPanel::Typography,
                ReaderSubPanel::Frontlight,
                ReaderSubPanel::Thoughts,
                ReaderSubPanel::Notes,
            ] {
                let _ = rt.dispatch(Action::ReaderSetSubPanel(panel)).unwrap();
                rt.backend().assert_min_touch_targets(rt.arena());
            }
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

            // 6. Auxiliary screens (Notes, Statistics) + Settings screen + local TXT import.
            let imports_dir = dir.path().join("imports");
            fs::create_dir_all(&imports_dir).unwrap();
            fs::write(
                imports_dir.join("local-sample.txt"),
                "Chapter 1\n\nA local plain text sample imported into WeRead.\n",
            )
            .unwrap();

            for tab in [AuxTab::Notes, AuxTab::Statistics] {
                let _ = rt.dispatch(Action::SelectAuxTab(tab)).unwrap();
                rt.backend().assert_min_touch_targets(rt.arena());
            }
            assert!(rt.app().stats_report.seconds > 0);
            let _ = rt
                .dispatch(Action::SelectNavTab(NavTab::Settings))
                .unwrap();
            assert_eq!(rt.app().screen, Screen::Settings);
            rt.backend().assert_min_touch_targets(rt.arena());
            let _ = rt.dispatch(Action::SelectSettingsGroup(1)).unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());
            let _ = rt.dispatch(Action::OpenTapZonesDialog).unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());
            let _ = rt.dispatch(Action::CloseSettingsDialogs).unwrap();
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

            rt.backend().assert_du_updates_strictly_binary();
        }
    }

    #[test]
    fn live_runtime_commands_apply_dark_mode_refresh_policy_and_frontlight_immediately() {
        let (_dir, rt) = make_runtime(DeviceProfile::Scribe, false);
        let mut core = EventLoopCore::new(rt).unwrap();
        core.render_initial_frame().unwrap();

        assert!(!core.runtime().theme().dark_surface);
        let _ = core.dispatch_action(Action::ToggleDarkMode).unwrap();
        assert!(core.runtime().theme().dark_surface);
        assert!(core.runtime().app().preferences.dark_mode);

        let _ = core
            .dispatch_action(Action::SetRefreshPreset(RefreshPreset::Fast))
            .unwrap();
        assert_eq!(core.runtime().app().refresh_preset, RefreshPreset::Fast);

        let _ = core
            .dispatch_action(Action::SetFullRefreshCadence(12))
            .unwrap();
        assert_eq!(core.runtime().app().full_refresh_every, 12);

        let _ = core.dispatch_action(Action::SetBrightness(18)).unwrap();
        assert_eq!(core.runtime().app().frontlight.brightness(), 18);
    }

    #[test]
    fn page_turn_debounces_progress_flush_without_per_turn_sqlite_write() {
        let (_dir, rt) = make_runtime(DeviceProfile::Paperwhite6, false);
        let mut core = EventLoopCore::new(rt).unwrap();
        core.render_initial_frame().unwrap();

        let _ = core
            .dispatch_action(Action::OpenReaderForBook {
                book_id: "demo-0".to_owned(),
                chapter_index: Some(0),
            })
            .unwrap();
        let _ = core.dispatch_action(Action::ReaderSetFontSize(44)).unwrap();
        assert!(core.runtime().app().reader.page_count() > 1);
        core.runtime_mut().app_mut().reader.controller.mark_flushed();

        let _ = core
            .dispatch_action(Action::ReaderNextPage { swipe: None })
            .unwrap();
        assert!(
            core.runtime().app().reader.controller.is_dirty(),
            "page turn must defer persistence instead of flushing synchronously"
        );
        assert!(
            !core.timers().is_empty(),
            "debounced flush timer must be scheduled after page turn"
        );

        let _ = core.dispatch_action(Action::FlushReadingProgress).unwrap();
        assert!(!core.runtime().app().reader.controller.is_dirty());
        let persisted = core
            .runtime()
            .app()
            .store
            .position("demo-0")
            .unwrap()
            .expect("persisted reading position");
        assert!(persisted.char_offset > 0);
    }

    #[test]
    fn rich_html_chapter_produces_headings_quotes_and_spans() {
        let theme = ThemeMetrics::for_profile(DeviceProfile::Scribe, false);
        let dir = tempfile::tempdir().unwrap();
        let mut reader = ReaderState::empty(DeviceProfile::Scribe, dir.path());
        let html = "<html><body><h1>Title Heading</h1><blockquote>A classic quote</blockquote><p>Body paragraph text.</p></body></html>";
        reader.set_chapter_content(Some(html), "fallback", &theme);
        assert!(!reader.rich_blocks.is_empty());
        assert!(
            reader.rich_spans.iter().any(|s| s.style.bold),
            "expected bold span for heading"
        );
        assert!(
            reader.rich_spans.iter().any(|s| s.style.dashed_underline),
            "expected quote styling span"
        );
    }

    #[test]
    fn cover_cache_enforces_weighted_lru_and_ink_store_roundtrips() {
        let mut covers = CoverCache::empty();
        for i in 0..160u64 {
            let img = GrayImageRef::from_vec(vec![0x80; 64 * 64], 64, 64, i + 1, SurfaceClass::PhotoRaw);
            covers.insert(format!("book-{i}"), img);
        }
        assert!(covers.len() <= 128, "WeightedLru must enforce max_entries cap");

        let dir = tempfile::tempdir().unwrap();
        let ink_path = dir.path().join("ink.kink");
        let mut store = InkAnnotationStore::new();
        let key = AnnotationPageKey::new("demo-0", 0, 42);
        let mut stroke = StylusStroke::new(StylusTool::Pen, 4096, 2.0, 6.0, 12.0, 0x00);
        stroke.push(StylusPoint {
            x: 100,
            y: 200,
            pressure: 2048,
            tilt_x: 0,
            tilt_y: 0,
            time_ms: 10,
        });
        store.add_stroke(key.clone(), stroke);
        store.save_atomic(&ink_path, false).unwrap();

        let reloaded = InkAnnotationStore::load_or_empty(&ink_path).unwrap();
        assert_eq!(reloaded.strokes(&key).len(), 1);
    }

    #[test]
    fn reader_chrome_toggle_keeps_dirty_ratio_under_25pct_and_restores_exact_pixels() {
        for profile in [DeviceProfile::Scribe, DeviceProfile::Paperwhite6] {
            let (_dir, mut rt) = make_runtime(profile, false);
            let _ = rt.render_frame(RefreshIntent::Auto).unwrap();

            let _ = rt
                .dispatch(Action::OpenReaderForBook {
                    book_id: "demo-0".to_owned(),
                    chapter_index: Some(0),
                })
                .unwrap();
            assert!(!rt.app().reader.chrome_visible);

            let baseline_pixels = rt.backend().pixels().to_vec();
            let (phys_w, phys_h) = rt.backend().geometry().canvas_size();

            let open_plan = rt.dispatch(Action::ReaderToggleChrome).unwrap();
            assert!(rt.app().reader.chrome_visible);
            assert!(
                (2..=kindle_eink_ui::MAX_DAMAGE_RECTS).contains(&open_plan.rect_count),
                "expected disjoint damage bands (top status+header & bottom tab bar) on {profile:?}, got {}",
                open_plan.rect_count
            );
            let open_frame_idx = rt.backend().history().len() - 1;
            // New design system P12/P23: KS1 top (36+72=108) + bottom (74) = 182/1240 = 14.7%;
            // KPW6 top (32+60=92) + bottom (60) = 152/848 = 17.9% (strictly < 25% on both devices!).
            rt.backend().assert_dirty_ratio_below(open_frame_idx, 0.25);
            rt.backend().assert_min_touch_targets(rt.arena());

            let center_y = (phys_h / 2) as usize;
            for x in (64..(phys_w as usize - 64)).step_by(29) {
                let idx = center_y * (phys_w as usize) + x;
                assert_eq!(
                    rt.backend().pixels()[idx],
                    baseline_pixels[idx],
                    "center reader pixel altered on {profile:?}"
                );
            }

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
        let mut input =
            TextInputState::new("Search").with_policy(AdmissionPolicy::search_query(12, 8));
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

        assert!(
            core.handle_touch(TouchEvent::Down {
                x: 400,
                y: 400,
                time_ms: 10,
            })
            .unwrap()
            .is_none()
        );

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

            assert!(rt.app().preferences.reader.print_typography);
            assert!(rt.app().reader.print_typography);
            let cfg_on = rt.app().reader.layout_config;
            assert!(cfg_on.punctuation_compression);
            assert!(cfg_on.cjk_latin_spacing);
            assert!(cfg_on.hanging_punctuation);
            assert!(cfg_on.optimal_line_break);

            let _ = rt.dispatch(Action::ReaderSetFontSize(30)).unwrap();
            if rt.app().reader.page_count() > 1 {
                let _ = rt
                    .dispatch(Action::ReaderNextPage { swipe: None })
                    .unwrap();
            }
            let before_byte = rt.app().reader.current_byte_offset();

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
            let toolbar_top = viewport_h - i32::from(reader_view::unified_bottom_bar_height(&theme));
            let print_chip = rt
                .arena()
                .hit_boxes
                .iter()
                .find(|hb| matches!(hb.action, Action::Reader(ReaderAction::ToggleCjkSqueeze)))
                .expect("CJK Squeeze toggle chip must exist in unified Typography tab");
            let print_rect = print_chip.touch_rect;
            assert!(
                print_rect.y >= theme.header_height as i32
                    && print_rect.y + print_rect.h <= toolbar_top,
                "Typography panel CJK Squeeze toggle overlaps chrome on {profile:?}: print={print_rect:?}, header={}, toolbar_top={toolbar_top}",
                theme.header_height
            );

            // Verify Dark Mode toggle sits cleanly inside the unified Display tab.
            let _ = rt
                .dispatch(Action::ReaderSetSubPanel(ReaderSubPanel::Frontlight))
                .unwrap();
            rt.backend().assert_min_touch_targets(rt.arena());
            for hb in &rt.arena().hit_boxes {
                let r = hb.touch_rect;
                assert!(
                    r.x >= 0 && r.y >= 0 && r.x + r.w <= viewport_w && r.y + r.h <= viewport_h,
                    "Display tab hit box {:?} overflows {profile:?} viewport ({viewport_w}x{viewport_h}): {r:?}",
                    hb.action
                );
            }
            let dark_row = rt
                .arena()
                .hit_boxes
                .iter()
                .find(|hb| matches!(hb.action, Action::Reader(ReaderAction::ToggleDarkMode)))
                .expect("Dark Mode toggle row must exist in unified Display tab");
            let dark_rect = dark_row.touch_rect;
            assert!(
                dark_rect.y >= theme.header_height as i32
                    && dark_rect.y + dark_rect.h <= toolbar_top,
                "Display panel Dark Mode toggle overlaps chrome on {profile:?}: dark={dark_rect:?}, header={}, toolbar_top={toolbar_top}",
                theme.header_height
            );

            let _ = rt
                .dispatch(Action::Reader(ReaderAction::ToggleCjkSqueeze))
                .unwrap();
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

    #[test]
    fn otp_qr_login_state_transitions_and_keypad_touch_targets_on_both_devices() {
        for profile in [DeviceProfile::Scribe, DeviceProfile::Paperwhite6] {
            let (_dir, mut rt) = make_runtime(profile, false);
            let _ = rt.render_frame(RefreshIntent::Auto).unwrap();

            let _ = rt.dispatch(Action::OpenAuth).unwrap();
            let generation = rt.app().auth_qr_generation;

            let _ = rt
                .dispatch(Action::BackendQrChallenge {
                    generation,
                    uid: "otp-test-uid".to_owned(),
                    confirm_url: "https://weread.qq.com/web/confirm?uid=otp-test-uid".to_owned(),
                })
                .unwrap();
            assert!(!rt.app().auth_need_otp);
            assert_eq!(rt.app().auth_qr_uid, "otp-test-uid");

            let _ = rt
                .dispatch(Action::BackendQrNeedCode {
                    generation,
                    uid: "otp-test-uid".to_owned(),
                })
                .unwrap();
            assert!(rt.app().auth_need_otp);
            rt.backend().assert_min_touch_targets(rt.arena());

            for digit in ['4', '8', '2', '9', '5'] {
                let _ = rt.dispatch(Action::AuthOtpDigit(digit)).unwrap();
            }
            // Capped at 4 digits.
            assert_eq!(rt.app().auth_otp_digits, "4829");

            let _ = rt.dispatch(Action::AuthOtpBackspace).unwrap();
            assert_eq!(rt.app().auth_otp_digits, "482");
            let _ = rt.dispatch(Action::AuthOtpClear).unwrap();
            assert!(rt.app().auth_otp_digits.is_empty());

            for digit in ['1', '2', '3', '4'] {
                let _ = rt.dispatch(Action::AuthOtpDigit(digit)).unwrap();
            }
            let _ = rt.dispatch(Action::AuthOtpSubmit).unwrap();
            assert!(rt.app().auth_otp_submitting);

            // Code mismatch keeps OTP entry active and clears digits.
            let _ = rt
                .dispatch(Action::BackendQrCodeMismatch { generation })
                .unwrap();
            assert!(rt.app().auth_need_otp);
            assert!(rt.app().auth_otp_digits.is_empty());
            assert!(!rt.app().auth_otp_submitting);

            // Successful login clears OTP state and switches to Library.
            let _ = rt
                .dispatch(Action::BackendLoginSucceeded {
                    account_label: "Tester (123) [Web]".to_owned(),
                })
                .unwrap();
            assert!(!rt.app().auth_need_otp);
            assert_eq!(rt.app().screen, Screen::Library);
            assert_eq!(rt.app().account_label, "Tester (123) [Web]");

            // Explicit Sign Out clears account label cleanly.
            let _ = rt.dispatch(Action::SignOut).unwrap();
            assert_eq!(rt.app().account_label, i18n::text("not_signed_in"));
            rt.backend().assert_du_updates_strictly_binary();
        }
    }

    #[test]
    fn real_elapsed_seconds_tracking_persists_reading_sessions_and_pauses_during_sleep() {
        let (_dir, mut rt) = make_runtime(DeviceProfile::Scribe, false);
        let _ = rt.render_frame(RefreshIntent::Auto).unwrap();
        let _ = rt
            .dispatch(Action::OpenReaderForBook {
                book_id: "demo-0".to_owned(),
                chapter_index: Some(0),
            })
            .unwrap();

        let t0 = Instant::now();
        rt.app_mut()
            .reader
            .reset_for_book_at("demo-0", "Demo Book", 3, t0);
        // Simulate 42s active reading, then 58s paused during sleep, then 20s active reading.
        assert_eq!(
            rt.app()
                .reader
                .active_reading_elapsed_secs(t0 + Duration::from_secs(42)),
            42
        );
        rt.app_mut()
            .reader
            .pause_reading_session(t0 + Duration::from_secs(42));
        assert_eq!(
            rt.app()
                .reader
                .active_reading_elapsed_secs(t0 + Duration::from_secs(100)),
            42
        );
        rt.app_mut()
            .reader
            .resume_reading_session(t0 + Duration::from_secs(100));

        let delta1 = rt
            .app_mut()
            .flush_reader_progress_at(t0 + Duration::from_secs(120));
        assert_eq!(delta1, 62);

        let session_id = rt.app().reader.session_id.clone();
        let persisted_sessions = rt
            .app()
            .store
            .sessions(0, Utc::now().timestamp() + 86_400)
            .unwrap();
        let row = persisted_sessions
            .iter()
            .find(|s| s.id == session_id)
            .expect("reading_sessions row must be persisted");
        assert_eq!(row.book_id, "demo-0");
        assert_eq!(row.seconds, 62);

        // Second flush after 15 more seconds reports incremental delta = 15 and total = 77.
        let delta2 = rt
            .app_mut()
            .flush_reader_progress_at(t0 + Duration::from_secs(135));
        assert_eq!(delta2, 15);
        let persisted_sessions_2 = rt
            .app()
            .store
            .sessions(0, Utc::now().timestamp() + 86_400)
            .unwrap();
        let row2 = persisted_sessions_2
            .iter()
            .find(|s| s.id == session_id)
            .expect("updated reading_sessions row");
        assert_eq!(row2.seconds, 77);
    }

    #[test]
    fn batch_auxiliary_sqlite_queries_load_annotations_and_bookmarks_without_n_plus_1() {
        let (_dir, mut rt) = make_runtime(DeviceProfile::Paperwhite6, false);
        let now = Utc::now().timestamp();
        rt.app()
            .store
            .upsert_book(&Book {
                id: "article:skip-me".to_owned(),
                title: "Article fixture".to_owned(),
                source: "weread".to_owned(),
                ..Book::default()
            })
            .unwrap();

        for (i, book_id) in ["demo-0", "demo-1", "article:skip-me"].iter().enumerate() {
            rt.app()
                .store
                .save_annotation(&Annotation {
                    id: format!("batch-ann-{i}"),
                    book_id: (*book_id).to_owned(),
                    chapter_index: 0,
                    start: 1,
                    end: 12,
                    quote: format!("Quote {i}"),
                    note: format!("Thought {i}"),
                    created_at: now + i as i64,
                })
                .unwrap();
            rt.app()
                .store
                .save_bookmark(&Bookmark {
                    id: format!("batch-bm-{i}"),
                    book_id: (*book_id).to_owned(),
                    chapter_index: 0,
                    char_offset: (i as u32 + 1) * 10,
                    label: format!("Mark {i}"),
                    created_at: now + i as i64,
                })
                .unwrap();
        }

        let anns = rt.app().store.list_all_annotations(64).unwrap();
        assert!(anns.iter().any(|a| a.id == "batch-ann-0"));
        assert!(anns.iter().any(|a| a.id == "batch-ann-1"));
        assert!(!anns.iter().any(|a| a.book_id.starts_with("article:")));

        let bms = rt.app().store.list_all_bookmarks(64).unwrap();
        assert!(bms.iter().any(|b| b.id == "batch-bm-0"));
        assert!(bms.iter().any(|b| b.id == "batch-bm-1"));
        assert!(!bms.iter().any(|b| b.book_id.starts_with("article:")));

        rt.app_mut().reload_auxiliary_data();
        assert!(rt.app().all_notes.iter().any(|n| n.excerpt == "Thought 0"));
        assert!(rt.app().all_notes.iter().any(|n| n.excerpt == "Mark 1"));
        assert!(
            !rt.app()
                .all_notes
                .iter()
                .any(|n| n.book_id.starts_with("article:"))
        );
    }

    #[test]
    fn zero_copy_arc_page_scene_unified_reader_kit_render_and_inline_image_lightbox() {
        struct DirectUnifiedHost<'a>(&'a ReaderState, &'a SystemStatusSnapshot, &'a [ReaderFontEntry]);
        impl EinkApp for DirectUnifiedHost<'_> {
            type Action = ReaderAction;
            fn update(&mut self, _action: ReaderAction, _ctx: &mut AppContext<ReaderAction>) {}
            fn view(&self, ui: &mut Ui<'_, ReaderAction>) {
                render_unified_reader_view(ui, self.0, self.1, self.2);
            }
        }

        for profile in [DeviceProfile::Scribe, DeviceProfile::Paperwhite6] {
            let (_dir, mut rt) = make_runtime(profile, false);
            let theme = ThemeMetrics::for_profile(profile, false);
            let _ = rt.render_frame(RefreshIntent::Auto).unwrap();
            let _ = rt
                .dispatch(Action::OpenReaderForBook {
                    book_id: "demo-0".to_owned(),
                    chapter_index: Some(0),
                })
                .unwrap();

            // Load HTML chapter with an inline illustration and single-pass paginate.
            let html = "<html><body><h1>Illustrated Chapter</h1><p>Opening paragraph text.</p><img src=\"https://res.weread.qq.com/demo/fig1.jpg\" alt=\"Figure 1\"/><p>Closing paragraph text.</p></body></html>";
            rt.app_mut()
                .reader
                .set_chapter_content(Some(html), "fallback", &theme);
            let measurer = rt.app().active_measurer();
            let _ = rt.app_mut().reader.repaginate(&theme, measurer, Some(0));
            assert_eq!(rt.app().reader.image_anchors.len(), 1);
            let img_id = rt.app().reader.image_anchors[0].image_id.clone();

            // Attach decoded GrayImageRef as if delivered off-thread by BackendWorker.
            let mut pixels = vec![220u8; 200 * 140];
            for y in 0..140u32 {
                for x in 0..200u32 {
                    if ((x / 10) + (y / 10)) % 2 == 0 {
                        pixels[(y * 200 + x) as usize] = 64;
                    }
                }
            }
            let img = GrayImageRef::from_vec(pixels, 200, 140, 77, SurfaceClass::PhotoRaw);
            let _ = rt
                .dispatch(Action::BackendInlineImageReady {
                    book_id: "demo-0".to_owned(),
                    chapter_index: 0,
                    image_id: img_id,
                    image: img,
                })
                .unwrap();

            // Verify true zero-copy `Arc<LaidOutPage>` pointer identity inside `PageScene::Composite`.
            let current_arc = rt.app().reader.current_page().expect("current page");
            let scene = rt.app().reader.build_page_scene().expect("composite scene");
            let PageScene::Composite(comp) = &scene else {
                panic!("expected PageScene::Composite");
            };
            assert!(
                Arc::ptr_eq(&current_arc, &comp.page),
                "PageScene::Composite must share zero-copy Arc<LaidOutPage>"
            );
            assert_eq!(comp.inline_images.len(), 1);

            // Verify WeRead Thoughts App Tab and top-bar search are registered via ReaderAppConfig.
            let cfg = &rt.app().reader.unified.panel.app_config;
            assert!(cfg.search);
            assert!(!cfg.script);
            assert_eq!(cfg.tabs.len(), 1);
            assert_eq!(cfg.tabs[0].id, "thoughts");

            // Render directly via `kindle_reader_kit::render_reader_view`.
            let direct_backend = match profile {
                DeviceProfile::Scribe => HeadlessBackend::new_ksc(),
                _ => HeadlessBackend::new_kpw6(),
            };
            let mut direct_rt = EinkRuntime::new(
                DirectUnifiedHost(
                    &rt.app().reader,
                    &rt.app().status_snapshot,
                    &rt.app().discovered_fonts,
                ),
                direct_backend,
                theme,
            );
            direct_rt.render_frame(RefreshIntent::CleanFlash).unwrap();
            direct_rt.backend().assert_du_updates_strictly_binary();

            // Open inline image lightbox, zoom in, render, and close.
            let _ = rt
                .dispatch(Action::Reader(ReaderAction::OpenInlineImage(0)))
                .unwrap();
            assert!(rt.app().reader.unified.lightbox().is_some());
            assert_eq!(
                rt.app().reader.unified.lightbox().unwrap().caption.as_deref(),
                Some("Figure 1")
            );
            let _ = rt
                .dispatch(Action::Reader(ReaderAction::LightboxZoomStep(2)))
                .unwrap();
            assert!(rt.app().reader.unified.lightbox().unwrap().is_zoomed());
            rt.backend().assert_min_touch_targets(rt.arena());

            let _ = rt
                .dispatch(Action::Reader(ReaderAction::CloseLightbox))
                .unwrap();
            assert!(rt.app().reader.unified.lightbox().is_none());

            // Triggering "open_book_notes" from WeRead Thoughts App Tab routes cleanly to Notes.
            let _ = rt
                .dispatch(Action::Reader(ReaderAction::AppAction(
                    "open_book_notes".to_owned(),
                )))
                .unwrap();
            assert_eq!(rt.app().screen, Screen::Auxiliary);
            assert_eq!(rt.app().aux_tab, AuxTab::Notes);
            rt.backend().assert_du_updates_strictly_binary();
        }
    }

    #[test]
    fn html_chapter_prelayout_and_off_thread_cover_wrg8_cache_roundtrip() {
        let (dir, mut rt) = make_runtime(DeviceProfile::Scribe, false);
        let theme = ThemeMetrics::for_profile(DeviceProfile::Scribe, false);
        let _ = rt.render_frame(RefreshIntent::Auto).unwrap();
        let _ = rt
            .dispatch(Action::OpenReaderForBook {
                book_id: "demo-0".to_owned(),
                chapter_index: Some(0),
            })
            .unwrap();

        // Feed a pre-parsed HTML chapter into ChapterPrelayoutWorker via BackendNeighborParsed.
        let html = "<html><body><h2>Chapter Two</h2><p>HTML neighbor text pre-laid out off UI thread.</p></body></html>";
        let parsed = reader_view::parse_chapter_content_with_colors(
            Some(html),
            "fallback",
            theme.palette.secondary,
            theme.palette.pale,
            theme.palette.muted,
        );
        let _ = rt
            .dispatch(Action::BackendNeighborParsed {
                book_id: "demo-0".to_owned(),
                chapter_index: 1,
                content: parsed,
            })
            .unwrap();

        // Wait briefly for the prelayout worker thread to finish paginating chapter 1.
        let deadline = Instant::now() + Duration::from_secs(2);
        while rt.app().reader.take_prelaid_chapter(1, &theme).is_none() {
            if Instant::now() >= deadline {
                panic!("HTML neighbor chapter was not pre-laid out in time");
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        // Off-thread cover WRG8 encode + disk reload roundtrip.
        let img = image::GrayImage::from_fn(320, 480, |x, y| {
            image::Luma([((x + y) % 256) as u8])
        });
        let mut png_bytes = Vec::new();
        {
            use image::ImageEncoder;
            image::codecs::png::PngEncoder::new(&mut png_bytes)
                .write_image(img.as_raw(), 320, 480, image::ExtendedColorType::L8)
                .unwrap();
        }
        let covers_dir = dir.path().join("covers");
        let prepared =
            covers::prepare_and_cache_cover_off_thread(&covers_dir, "book-wrg8", &png_bytes, 10)
                .expect("off-thread WRG8 cover preparation");
        assert!(prepared.width <= covers::COVER_TARGET_W);
        assert!(prepared.height <= covers::COVER_TARGET_H);

        let reloaded =
            covers::load_cached_cover_off_thread(&covers_dir, "book-wrg8", "", 11)
                .expect("reload cached WRG8 cover off-thread");
        assert_eq!(reloaded.width, prepared.width);
        assert_eq!(reloaded.height, prepared.height);
    }

    #[test]
    fn kpw6_and_ks1_portrait_chrome_dirty_ratio_and_zero_hitbox_overflow() {
        fn assert_hitboxes_in_bounds(
            rt: &EinkRuntime<WereadEinkApp, HeadlessBackend>,
            label: &str,
        ) {
            let vw = rt.theme().logical_width as i32;
            let vh = rt.theme().logical_height as i32;
            rt.backend().assert_min_touch_targets(rt.arena());
            for hb in &rt.arena().hit_boxes {
                let r = hb.touch_rect;
                assert!(
                    r.x >= 0 && r.y >= 0 && r.x + r.w <= vw && r.y + r.h <= vh,
                    "{label}: hit box {:?} overflows {vw}x{vh}: {r:?}",
                    hb.action
                );
            }
        }

        let portrait_theme = ThemeMetrics::for_profile(DeviceProfile::Paperwhite6, false);
        assert_eq!(
            (portrait_theme.logical_width, portrait_theme.logical_height),
            (636, 848)
        );
        assert_eq!(
            (portrait_theme.physical_width, portrait_theme.physical_height),
            (1272, 1696)
        );

        for profile in [DeviceProfile::Paperwhite6, DeviceProfile::Scribe] {
            let (_dir, mut rt) = make_runtime(profile, false);
            let mode = if profile.is_scribe() { "KS1-portrait" } else { "KPW6-portrait" };

            // 1. Library
            let _ = rt.render_frame(RefreshIntent::Auto).unwrap();
            assert_hitboxes_in_bounds(&rt, &format!("{mode}/library"));

            // 2. Bookstore/Search with long recent-search query tags + open touch keyboard
            rt.app_mut().recent_queries = vec![
                "这是一段非常非常长的微信读书搜索词测试".to_owned(),
                "另一条超长的历史搜索记录芯片".to_owned(),
                "第三条历史搜索记录".to_owned(),
                "a".to_owned(),
            ];
            let _ = rt
                .dispatch(Action::SelectNavTab(NavTab::Bookstore))
                .unwrap();
            assert_hitboxes_in_bounds(&rt, &format!("{mode}/bookstore-recent-tags"));

            let _ = rt.dispatch(Action::FocusSearchInput).unwrap();
            assert!(rt.app().ime.is_open());
            assert_hitboxes_in_bounds(&rt, &format!("{mode}/bookstore-keyboard-open"));
            let _ = rt.dispatch(Action::ExecuteSearch).unwrap();

            // 3. Book Detail
            let _ = rt
                .dispatch(Action::OpenBookDetail("demo-0".to_owned()))
                .unwrap();
            assert_hitboxes_in_bounds(&rt, &format!("{mode}/detail"));

            // 4. Live Reader via generic `render_reader_view_mapped`
            let _ = rt
                .dispatch(Action::OpenReaderForBook {
                    book_id: "demo-0".to_owned(),
                    chapter_index: Some(0),
                })
                .unwrap();
            let baseline = rt.backend().pixels().to_vec();

            let _ = rt
                .dispatch(Action::Reader(ReaderAction::ToggleChrome))
                .unwrap();
            let toggle_dirty = rt.backend().last_frame().unwrap().dirty_ratio;
            assert!(
                toggle_dirty < 0.25,
                "{mode} chrome toggle dirty ratio must be < 0.25, got {toggle_dirty:.4}"
            );
            assert!(
                rt.arena().hit_boxes.iter().any(|hb| {
                    matches!(hb.action, Action::Reader(ReaderAction::SelectTab(ReaderPanelTab::App(0))))
                }),
                "{mode}: bottom tab bar must expose WeRead Thoughts App Tab"
            );
            assert!(
                rt.arena().hit_boxes.iter().any(|hb| {
                    matches!(hb.action, Action::Reader(ReaderAction::OpenInBookSearch))
                }),
                "{mode}: top bar must expose in-book search button"
            );
            assert_hitboxes_in_bounds(&rt, &format!("{mode}/reader-chrome"));

            // Exercise TOC drawer, Display panel, Text panel, Thoughts App Tab, Chapter Thoughts drawer.
            let _ = rt
                .dispatch(Action::Reader(ReaderAction::OpenDrawer(ReaderDrawerTab::Toc)))
                .unwrap();
            assert_hitboxes_in_bounds(&rt, &format!("{mode}/reader-drawer-toc"));
            let _ = rt
                .dispatch(Action::Reader(ReaderAction::OpenDrawer(ReaderDrawerTab::Bookmarks)))
                .unwrap();
            assert_hitboxes_in_bounds(&rt, &format!("{mode}/reader-drawer-bookmarks"));
            let _ = rt.dispatch(Action::Reader(ReaderAction::CloseDrawer)).unwrap();

            for tab in [
                ReaderPanelTab::Display,
                ReaderPanelTab::ModeSettings,
                ReaderPanelTab::App(0),
            ] {
                let _ = rt
                    .dispatch(Action::Reader(ReaderAction::SelectTab(tab)))
                    .unwrap();
                assert_hitboxes_in_bounds(&rt, &format!("{mode}/reader-tab-{tab:?}"));
            }

            // Exercise WeRead chapter thoughts drawer & in-book search overlay.
            let _ = rt
                .dispatch(Action::ReaderSetSubPanel(ReaderSubPanel::Notes))
                .unwrap();
            assert_hitboxes_in_bounds(&rt, &format!("{mode}/reader-thoughts-drawer"));
            let _ = rt
                .dispatch(Action::Reader(ReaderAction::CloseChrome))
                .unwrap();
            assert_eq!(rt.backend().pixels(), baseline.as_slice());

            let _ = rt
                .dispatch(Action::Reader(ReaderAction::OpenInBookSearch))
                .unwrap();
            assert!(rt.app().reader.in_book_search_open);
            assert_hitboxes_in_bounds(&rt, &format!("{mode}/reader-in-book-search"));
            let _ = rt.dispatch(Action::ReaderCloseInBookSearch).unwrap();

            // Exercise inline-image Lightbox at 2x physical resolution.
            let html = "<html><body><p>Text</p><img src=\"https://res.weread.qq.com/demo/fig.jpg\" alt=\"Fig\"/></body></html>";
            let cur_theme = *rt.theme();
            rt.app_mut()
                .reader
                .set_chapter_content(Some(html), "Text", &cur_theme);
            let measurer = rt.app().active_measurer();
            let _ = rt.app_mut().reader.repaginate(&cur_theme, measurer, Some(0));
            let img_id = rt.app().reader.image_anchors[0].image_id.clone();
            let img = GrayImageRef::from_vec(vec![160u8; 200 * 140], 200, 140, 88, SurfaceClass::PhotoRaw);
            let _ = rt
                .dispatch(Action::BackendInlineImageReady {
                    book_id: "demo-0".to_owned(),
                    chapter_index: 0,
                    image_id: img_id,
                    image: img,
                })
                .unwrap();
            let _ = rt
                .dispatch(Action::Reader(ReaderAction::OpenInlineImage(0)))
                .unwrap();
            let _ = rt
                .dispatch(Action::Reader(ReaderAction::LightboxZoomStep(1)))
                .unwrap();
            assert_hitboxes_in_bounds(&rt, &format!("{mode}/reader-lightbox"));
            let _ = rt
                .dispatch(Action::Reader(ReaderAction::CloseLightbox))
                .unwrap();

            // 5. Auth QR & OTP keypad
            let _ = rt.dispatch(Action::OpenAuth).unwrap();
            assert_hitboxes_in_bounds(&rt, &format!("{mode}/auth-qr"));
            let qr_gen = rt.app().auth_qr_generation;
            let _ = rt
                .dispatch(Action::BackendQrNeedCode {
                    generation: qr_gen,
                    uid: "kpw6-uid".to_owned(),
                })
                .unwrap();
            assert_hitboxes_in_bounds(&rt, &format!("{mode}/auth-otp"));

            // 6. Auxiliary (Notes, Statistics) + Settings (KS1 two-pane / KPW6 two-level)
            for tab in [AuxTab::Notes, AuxTab::Statistics] {
                let _ = rt.dispatch(Action::SelectAuxTab(tab)).unwrap();
                assert_hitboxes_in_bounds(&rt, &format!("{mode}/aux-{tab:?}"));
            }
            let _ = rt
                .dispatch(Action::SelectNavTab(NavTab::Settings))
                .unwrap();
            assert_hitboxes_in_bounds(&rt, &format!("{mode}/settings-index"));
            let _ = rt.dispatch(Action::SelectSettingsGroup(1)).unwrap();
            assert_hitboxes_in_bounds(&rt, &format!("{mode}/settings-display"));
            let _ = rt.dispatch(Action::OpenTapZonesDialog).unwrap();
            assert_hitboxes_in_bounds(&rt, &format!("{mode}/settings-tap-zones"));
            let _ = rt.dispatch(Action::CloseSettingsDialogs).unwrap();

            rt.backend().assert_du_updates_strictly_binary();
        }
    }

    #[test]
    fn scribe3_no_frontlight_disables_brightness_and_uses_scribe3_headless_geometry() {
        let (_dir, rt) = make_runtime(DeviceProfile::Scribe3NoFrontlight, false);
        let caps = rt.app().frontlight.capabilities();
        assert!(
            !caps.brightness,
            "Scribe3NoFrontlight must report caps.brightness == false"
        );
        assert!(
            !caps.warmth,
            "Scribe3NoFrontlight must report caps.warmth == false"
        );
        assert_eq!(
            rt.backend().profile(),
            DeviceProfile::Scribe3NoFrontlight
        );
        assert_eq!(rt.backend().geometry().canvas_size(), (1980, 2640));

        let (_dir_scribe, rt_scribe) = make_runtime(DeviceProfile::Scribe, false);
        let scribe_caps = rt_scribe.app().frontlight.capabilities();
        assert!(scribe_caps.brightness);
        assert!(scribe_caps.warmth);
    }

    #[test]
    fn batched_bookmarks_query_orders_bounds_and_isolates_by_book() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("library.sqlite")).unwrap();
        for book_id in ["book-1", "book-2"] {
            store
                .upsert_book(&crate::domain::Book {
                    id: book_id.to_owned(),
                    title: format!("Title {book_id}"),
                    author: "Author".to_owned(),
                    category: String::new(),
                    intro: String::new(),
                    cover_url: String::new(),
                    source: "local".to_owned(),
                    progress: 0.0,
                    total_chapters: 3,
                    cached_chapters: 0,
                    updated: false,
                    finished: false,
                    on_shelf: true,
                })
                .unwrap();
        }
        for (id, book_id, chapter_index, char_offset, label) in [
            ("bm-b1-ch2", "book-1", 2, 10, "Ch 2"),
            ("bm-b1-ch0-late", "book-1", 0, 120, "Ch 0 late"),
            ("bm-b1-ch0-early", "book-1", 0, 15, "Ch 0 early"),
            ("bm-b2-ch0", "book-2", 0, 5, "Other book"),
        ] {
            store
                .save_bookmark(&Bookmark {
                    id: id.to_owned(),
                    book_id: book_id.to_owned(),
                    chapter_index,
                    char_offset,
                    label: label.to_owned(),
                    created_at: 1_700_000_000,
                })
                .unwrap();
        }

        let ordered = load_bounded_bookmarks(&store, "book-1", 64);
        let ids: Vec<&str> = ordered.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(ids, vec!["bm-b1-ch0-early", "bm-b1-ch0-late", "bm-b1-ch2"]);

        let capped = load_bounded_bookmarks(&store, "book-1", 2);
        assert_eq!(capped.len(), 2);
        assert_eq!(capped[0].id, "bm-b1-ch0-early");
        assert_eq!(capped[1].id, "bm-b1-ch0-late");

        assert!(load_bounded_bookmarks(&store, "book-1", 0).is_empty());
    }
}

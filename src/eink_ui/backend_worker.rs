//! Non-blocking asynchronous WeRead online backend bridge.
//!
//! Spawns a lightweight 2-worker `tokio` runtime lazily on the first real
//! online/background request (zero threads or TLS initialization before Frame #1),
//! reuses a single lazily-opened SQLite worker thread (`BackendDb`) instead of
//! calling `Store::open` per task, persists `ChapterReadHints` per book across
//! sequential chapter fetches, decodes covers (`WRG8`) and inline chapter images
//! (`kindle-imaging`) off the UI thread, cancels stale navigation/search tasks
//! via `tokio::task::AbortHandle`, and pushes completion [`Action`] events back
//! into `EventLoopCore` via `kindle_eink_ui::AppProxy` (zero polling).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use chrono::{NaiveDate, Utc};
use kindle_eink_ui::{AppProxy, Gray};
use tokio::task::AbortHandle;

use crate::domain::{
    Annotation, Book, BookMetadata, Chapter, ContentStatus, ReadingSession,
};
use crate::jobs::LazyTokioRuntime;
use crate::session::SessionFile;
use crate::source::{
    AuthSession, ChapterReadHints, LoginFlow, QrLoginState,
    ReadingPosition as SourceReadingPosition, RemoteBook, RemoteChapter, SourceError,
    StatisticsPeriod, WeReadClient,
};
use crate::store::Store;

use super::Action;
use super::covers::{
    decode_gray_image_off_thread, load_cached_cover_off_thread, prepare_and_cache_cover_off_thread,
};
use super::reader_view::{InlineImageAnchor, parse_chapter_content_with_colors};

const MAX_COVER_DOWNLOAD_BYTES: usize = 2 * 1024 * 1024;
const MAX_INLINE_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_INLINE_IMAGES_PER_CHAPTER: usize = 12;
const MAX_CACHED_BOOK_HINTS: usize = 32;
const LOGIN_POLL_INTERVAL: Duration = Duration::from_secs(2);
const MAX_LOGIN_POLL_ATTEMPTS: usize = 150;

/// Compute the local cached HTML sidecar path for a chapter so rich HTML
/// formatting (headings, blockquotes, inline images) is preserved without
/// altering the SQLite schema.
pub fn chapter_html_path(data_dir: &Path, book_id: &str, chapter_index: u32) -> PathBuf {
    let safe_id: String = book_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect();
    data_dir
        .join("chapter-html")
        .join(format!("{safe_id}_{chapter_index}.html"))
}

/// Convert a [`RemoteBook`] returned by `WeReadClient` into an application
/// [`Book`] record ready for SQLite persistence.
pub fn remote_book_to_domain(remote: &RemoteBook, on_shelf: bool) -> Book {
    Book {
        id: remote.id.clone(),
        title: remote.title.clone(),
        author: remote.author.clone(),
        category: remote.category.clone(),
        intro: remote.intro.clone(),
        cover_url: remote.cover_url.clone(),
        source: "weread".to_owned(),
        progress: (remote.progress.min(100) as f32) / 100.0,
        total_chapters: remote.chapter_count,
        cached_chapters: 0,
        updated: false,
        finished: remote.finished || remote.progress >= 100,
        on_shelf,
    }
}

/// Convert a [`RemoteChapter`] returned by `WeReadClient::catalog` into a
/// [`Chapter`] header for SQLite persistence.
pub fn remote_chapter_to_domain(book_id: &str, remote: &RemoteChapter) -> Chapter {
    Chapter {
        id: remote.uid.clone(),
        book_id: book_id.to_owned(),
        index: remote.index,
        title: remote.title.clone(),
        cached: false,
        body: None,
        content_status: ContentStatus::Unknown,
        content_account_key: String::new(),
    }
}

/// Format a human-readable account label from a persisted [`AuthSession`].
pub fn format_account_label(session: &AuthSession) -> String {
    let base = if !session.account_name.is_empty() {
        format!("{} ({})", session.account_name, session.user_vid)
    } else if !session.user_vid.is_empty() {
        format!("VID {}", session.user_vid)
    } else {
        crate::i18n::text("account")
    };
    if !session.has_api_key() && session.has_web_session() {
        format!("{base} [Web]")
    } else {
        base
    }
}

fn format_source_error(err: &SourceError) -> String {
    match err {
        SourceError::Network | SourceError::Timeout => crate::i18n::text("network_unavailable"),
        SourceError::ApiKeyRequired => crate::i18n::text("api_key_required"),
        SourceError::WebLoginRequired => crate::i18n::text("web_login_required"),
        SourceError::LoginExpired => crate::i18n::text("session_expired"),
        SourceError::UnlockRequired => crate::i18n::text("content_unlock_required"),
        SourceError::ContentUnverified => crate::i18n::text("content_verify_required"),
        _ => crate::i18n::text("api_error"),
    }
}

/// Dedicated single-thread lazy SQLite executor for background tasks.
///
/// Opens `Store::open(&db_path)` ONCE lazily on first background DB access
/// instead of re-opening + running full DDL/recovery on every single task,
/// while remaining safe even when `Store` is `!Send`/`!Sync`.
type DbJob = Box<dyn FnOnce(&Store) + Send + 'static>;

struct BackendDb {
    db_path: PathBuf,
    sender: Mutex<Option<mpsc::Sender<DbJob>>>,
}

impl BackendDb {
    fn new(db_path: PathBuf) -> Self {
        Self {
            db_path,
            sender: Mutex::new(None),
        }
    }

    fn ensure_sender(&self) -> anyhow::Result<mpsc::Sender<DbJob>> {
        let mut guard = self
            .sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(tx) = guard.as_ref() {
            return Ok(tx.clone());
        }
        let (tx, rx) = mpsc::channel::<DbJob>();
        let path = self.db_path.clone();
        thread::Builder::new()
            .name("weread-bg-db".into())
            .spawn(move || {
                let Ok(store) = Store::open(&path) else {
                    return;
                };
                while let Ok(job) = rx.recv() {
                    job(&store);
                }
            })?;
        *guard = Some(tx.clone());
        Ok(tx)
    }

    async fn run<R, F>(&self, f: F) -> anyhow::Result<R>
    where
        R: Send + 'static,
        F: FnOnce(&Store) -> R + Send + 'static,
    {
        let tx = self.ensure_sender()?;
        let (res_tx, res_rx) = tokio::sync::oneshot::channel();
        let job: DbJob = Box::new(move |store| {
            let _ = res_tx.send(f(store));
        });
        tx.send(job)
            .map_err(|_| anyhow::anyhow!("background DB worker stopped"))?;
        res_rx
            .await
            .map_err(|_| anyhow::anyhow!("background DB worker dropped response"))
    }
}

fn parse_underline_range(range: &str, fallback_idx: usize) -> (u32, u32) {
    if let Some((a, b)) = range.split_once('-')
        && let (Ok(start), Ok(end)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>())
        && start < end
    {
        return (start, end);
    }
    let start = (fallback_idx as u32).saturating_mul(2);
    (start, start.saturating_add(1))
}

fn replace_abort_slot(slot: &Mutex<Option<AbortHandle>>, next: Option<AbortHandle>) {
    let mut guard = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(prev) = guard.take() {
        prev.abort();
    }
    *guard = next;
}

struct SharedBackend {
    data_dir: PathBuf,
    db: BackendDb,
    offline: bool,
    runtime: Arc<LazyTokioRuntime>,
    proxy: Mutex<Option<AppProxy<Action>>>,
    fallback_queue: Mutex<VecDeque<Action>>,
    session: Mutex<Option<AuthSession>>,
    client: Mutex<Option<Arc<WeReadClient>>>,
    anonymous_client: Mutex<Option<Arc<WeReadClient>>>,
    login_flow: Mutex<Option<LoginFlow>>,
    login_generation: AtomicU64,
    image_generation: AtomicU64,
    chapter_hints: Mutex<HashMap<String, ChapterReadHints>>,
    inflight_covers: Mutex<HashSet<String>>,
    inflight_chapters: Mutex<HashSet<(String, u32)>>,
    inflight_inline_images: Mutex<HashSet<(String, u32, String)>>,
    qr_abort: Mutex<Option<AbortHandle>>,
    search_abort: Mutex<Option<AbortHandle>>,
    detail_abort: Mutex<Option<AbortHandle>>,
    chapter_abort: Mutex<Option<AbortHandle>>,
    social_abort: Mutex<Option<AbortHandle>>,
}

impl SharedBackend {
    fn emit(&self, action: Action) {
        if let Ok(guard) = self.proxy.lock()
            && let Some(proxy) = guard.as_ref()
        {
            proxy.send(action);
            return;
        }
        if let Ok(mut queue) = self.fallback_queue.lock() {
            queue.push_back(action);
        }
    }

    fn next_image_generation(&self) -> u64 {
        self.image_generation.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn authenticated_client(&self) -> Result<Arc<WeReadClient>, SourceError> {
        {
            let guard = self
                .client
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(client) = guard.as_ref() {
                return Ok(Arc::clone(client));
            }
        }
        let session = {
            let guard = self
                .session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clone()
        };
        let Some(sess) = session.filter(AuthSession::is_configured) else {
            return Err(SourceError::WebLoginRequired);
        };
        let client = Arc::new(WeReadClient::new(sess)?);
        let mut guard = self
            .client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(Arc::clone(&client));
        Ok(client)
    }

    fn public_client(&self) -> Result<Arc<WeReadClient>, SourceError> {
        if let Ok(client) = self.authenticated_client() {
            return Ok(client);
        }
        let mut guard = self
            .anonymous_client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(client) = guard.as_ref() {
            return Ok(Arc::clone(client));
        }
        let client = Arc::new(WeReadClient::new(AuthSession::default())?);
        *guard = Some(Arc::clone(&client));
        Ok(client)
    }

    fn set_session(&self, session: AuthSession) -> Result<(), SourceError> {
        let client = Arc::new(WeReadClient::new(session.clone())?);
        *self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session);
        *self
            .client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(client);
        self.chapter_hints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        Ok(())
    }

    fn login_flow(&self) -> Result<LoginFlow, SourceError> {
        let mut guard = self
            .login_flow
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(flow) = guard.as_ref() {
            return Ok(flow.clone());
        }
        let flow = LoginFlow::new()?;
        *guard = Some(flow.clone());
        Ok(flow)
    }

    fn persist_updated_session(&self, client: &WeReadClient) {
        let latest = client.session();
        if latest.is_configured() {
            *self
                .session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(latest.clone());
            let _ = SessionFile::new(&self.data_dir).save(&latest);
        }
    }

    fn get_book_hints(&self, book_id: &str) -> ChapterReadHints {
        self.chapter_hints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(book_id)
            .cloned()
            .unwrap_or_default()
    }

    fn save_book_hints(&self, book_id: &str, hints: ChapterReadHints) {
        let mut guard = self
            .chapter_hints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= MAX_CACHED_BOOK_HINTS && !guard.contains_key(book_id) {
            guard.clear();
        }
        guard.insert(book_id.to_owned(), hints);
    }

    fn complete_login_session(
        &self,
        worker: &BackendWorker,
        generation: u64,
        session: AuthSession,
    ) {
        let has_api_key = session.has_api_key();
        let label = format_account_label(&session);
        if let Err(err) = SessionFile::new(&self.data_dir).save(&session) {
            self.emit(Action::BackendQrError {
                generation,
                message: format!("Save session failed: {err}"),
            });
            return;
        }
        if let Err(err) = self.set_session(session) {
            self.emit(Action::BackendQrError {
                generation,
                message: format_source_error(&err),
            });
            return;
        }
        self.emit(Action::BackendLoginSucceeded {
            account_label: label,
        });
        worker.sync_shelf();
        if has_api_key {
            worker.sync_statistics();
        }
    }
}

/// Async WeRead backend actor owned by [`super::WereadEinkApp`].
#[derive(Clone)]
pub struct BackendWorker {
    inner: Arc<SharedBackend>,
}

impl BackendWorker {
    pub fn new(
        data_dir: PathBuf,
        db_path: PathBuf,
        offline: bool,
        initial_session: Option<AuthSession>,
    ) -> Self {
        Self {
            inner: Arc::new(SharedBackend {
                data_dir,
                db: BackendDb::new(db_path),
                offline,
                runtime: Arc::new(LazyTokioRuntime::new()),
                proxy: Mutex::new(None),
                fallback_queue: Mutex::new(VecDeque::new()),
                session: Mutex::new(initial_session),
                client: Mutex::new(None),
                anonymous_client: Mutex::new(None),
                login_flow: Mutex::new(None),
                login_generation: AtomicU64::new(0),
                image_generation: AtomicU64::new(1),
                chapter_hints: Mutex::new(HashMap::new()),
                inflight_covers: Mutex::new(HashSet::new()),
                inflight_chapters: Mutex::new(HashSet::new()),
                inflight_inline_images: Mutex::new(HashSet::new()),
                qr_abort: Mutex::new(None),
                search_abort: Mutex::new(None),
                detail_abort: Mutex::new(None),
                chapter_abort: Mutex::new(None),
                social_abort: Mutex::new(None),
            }),
        }
    }

    /// Attach an [`AppProxy<Action>`] from `EventLoopCore::proxy()` so completed
    /// background jobs wake the main `poll(2)` loop immediately with zero polling.
    pub fn attach_proxy(&self, proxy: AppProxy<Action>) {
        let pending: Vec<Action> = {
            let mut q = self
                .inner
                .fallback_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            q.drain(..).collect()
        };
        if !pending.is_empty() {
            proxy.send_batch(pending);
        }
        *self
            .inner
            .proxy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(proxy);
    }

    /// Drain queued actions when running without an attached `EventLoopCore`
    /// (e.g. headless preview or unit tests).
    pub fn drain_fallback_actions(&self) -> Vec<Action> {
        let mut q = self
            .inner
            .fallback_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.drain(..).collect()
    }

    /// Return `true` when an authenticated WeRead session is configured
    /// (either full API key or web-cookie-only mode).
    pub fn is_authenticated(&self) -> bool {
        self.inner
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(AuthSession::is_configured)
    }

    /// Return `true` if the active session has a Skills API key.
    pub fn has_api_key(&self) -> bool {
        self.inner
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(AuthSession::has_api_key)
    }

    /// Return `true` if the worker was started in offline mode.
    pub fn is_offline(&self) -> bool {
        self.inner.offline
    }

    /// Cancel all active navigation/search background tasks via `AbortHandle`.
    pub fn cancel_navigation_tasks(&self) {
        replace_abort_slot(&self.inner.search_abort, None);
        replace_abort_slot(&self.inner.detail_abort, None);
        replace_abort_slot(&self.inner.chapter_abort, None);
        replace_abort_slot(&self.inner.social_abort, None);
        self.inner
            .inflight_chapters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Cancel any active QR login exchange.
    pub fn cancel_qr_login(&self) {
        self.inner.login_generation.fetch_add(1, Ordering::SeqCst);
        replace_abort_slot(&self.inner.qr_abort, None);
        if let Ok(guard) = self.inner.login_flow.lock()
            && let Some(flow) = guard.as_ref()
        {
            flow.cancel();
        }
    }

    /// Explicitly sign out: cancel all background tasks, clear in-memory
    /// credentials & chapter hints, and remove the persisted `account.json`.
    pub fn sign_out(&self) -> anyhow::Result<()> {
        self.cancel_qr_login();
        self.cancel_navigation_tasks();
        *self
            .inner
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .inner
            .client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.inner
            .chapter_hints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.inner
            .inflight_inline_images
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        SessionFile::new(&self.inner.data_dir).clear()
    }

    /// Start a real WeRead QR login flow (`LoginFlow::begin`) and continuously
    /// poll `LoginFlow::poll` in the background until confirmed, OTP required,
    /// expired, or cancelled.
    pub fn start_qr_login(&self) -> u64 {
        let generation = self.inner.login_generation.fetch_add(1, Ordering::SeqCst) + 1;
        replace_abort_slot(&self.inner.qr_abort, None);
        if self.inner.offline {
            self.inner.emit(Action::BackendQrError {
                generation,
                message: crate::i18n::text("offline_banner"),
            });
            return generation;
        }
        let Ok(handle) = self.inner.runtime.handle() else {
            self.inner.emit(Action::BackendQrError {
                generation,
                message: crate::i18n::text("network_unavailable"),
            });
            return generation;
        };
        let shared = Arc::clone(&self.inner);
        let worker_clone = self.clone();
        let join = handle.spawn(async move {
            let flow = match shared.login_flow() {
                Ok(f) => f,
                Err(err) => {
                    shared.emit(Action::BackendQrError {
                        generation,
                        message: format_source_error(&err),
                    });
                    return;
                }
            };
            let challenge = match flow.begin().await {
                Ok(c) => c,
                Err(err) => {
                    if shared.login_generation.load(Ordering::SeqCst) == generation {
                        shared.emit(Action::BackendQrError {
                            generation,
                            message: format_source_error(&err),
                        });
                    }
                    return;
                }
            };
            if shared.login_generation.load(Ordering::SeqCst) != generation {
                return;
            }
            let uid = challenge.uid.clone();
            shared.emit(Action::BackendQrChallenge {
                generation,
                uid: challenge.uid,
                confirm_url: challenge.confirm_url,
            });

            for _ in 0..MAX_LOGIN_POLL_ATTEMPTS {
                tokio::time::sleep(LOGIN_POLL_INTERVAL).await;
                if shared.login_generation.load(Ordering::SeqCst) != generation {
                    return;
                }
                match flow.poll(&uid, None).await {
                    Ok(QrLoginState::Pending) => {}
                    Ok(QrLoginState::NeedCode) => {
                        shared.emit(Action::BackendQrNeedCode {
                            generation,
                            uid: uid.clone(),
                        });
                        return;
                    }
                    Ok(QrLoginState::Expired) => {
                        shared.emit(Action::BackendQrExpired { generation });
                        return;
                    }
                    Ok(QrLoginState::CodeMismatch) => {
                        shared.emit(Action::BackendQrCodeMismatch { generation });
                        return;
                    }
                    Ok(QrLoginState::Authenticated(session)) => {
                        shared.complete_login_session(&worker_clone, generation, session);
                        return;
                    }
                    Err(err) => {
                        if !err.retryable() {
                            shared.emit(Action::BackendQrError {
                                generation,
                                message: format_source_error(&err),
                            });
                            return;
                        }
                    }
                }
            }
            if shared.login_generation.load(Ordering::SeqCst) == generation {
                shared.emit(Action::BackendQrExpired { generation });
            }
        });
        replace_abort_slot(&self.inner.qr_abort, Some(join.abort_handle()));
        generation
    }

    /// Submit a user-entered 4-digit OTP code for an active QR login challenge
    /// (`flow.poll(&uid, Some(&otp))`).
    pub fn submit_qr_otp(&self, generation: u64, uid: String, otp: String) {
        if self.inner.offline {
            self.inner.emit(Action::BackendQrError {
                generation,
                message: crate::i18n::text("offline_banner"),
            });
            return;
        }
        let Ok(handle) = self.inner.runtime.handle() else {
            self.inner.emit(Action::BackendQrError {
                generation,
                message: crate::i18n::text("network_unavailable"),
            });
            return;
        };
        let shared = Arc::clone(&self.inner);
        let worker_clone = self.clone();
        let join = handle.spawn(async move {
            if shared.login_generation.load(Ordering::SeqCst) != generation {
                return;
            }
            let flow = match shared.login_flow() {
                Ok(f) => f,
                Err(err) => {
                    shared.emit(Action::BackendQrError {
                        generation,
                        message: format_source_error(&err),
                    });
                    return;
                }
            };
            match flow.poll(&uid, Some(&otp)).await {
                Ok(QrLoginState::Authenticated(session)) => {
                    shared.complete_login_session(&worker_clone, generation, session);
                }
                Ok(QrLoginState::CodeMismatch) => {
                    shared.emit(Action::BackendQrCodeMismatch { generation });
                }
                Ok(QrLoginState::NeedCode) => {
                    shared.emit(Action::BackendQrNeedCode { generation, uid });
                }
                Ok(QrLoginState::Expired) => {
                    shared.emit(Action::BackendQrExpired { generation });
                }
                Ok(QrLoginState::Pending) => {
                    shared.emit(Action::BackendQrStatus {
                        generation,
                        status: crate::i18n::text("login_confirmed"),
                    });
                }
                Err(err) => {
                    shared.emit(Action::BackendQrError {
                        generation,
                        message: format_source_error(&err),
                    });
                }
            }
        });
        replace_abort_slot(&self.inner.qr_abort, Some(join.abort_handle()));
    }

    /// Synchronize the authenticated user's WeRead bookshelf into SQLite off
    /// the UI thread using the shared `BackendDb` connection.
    pub fn sync_shelf(&self) {
        if self.inner.offline {
            return;
        }
        let Ok(handle) = self.inner.runtime.handle() else {
            return;
        };
        let shared = Arc::clone(&self.inner);
        handle.spawn(async move {
            let client = match shared.authenticated_client() {
                Ok(c) => c,
                Err(err) => {
                    shared.emit(Action::BackendError {
                        message: format_source_error(&err),
                    });
                    return;
                }
            };
            match client.shelf_snapshot().await {
                Ok(snapshot) => {
                    shared.persist_updated_session(&client);
                    let books: Vec<Book> = snapshot
                        .books
                        .iter()
                        .map(|rb| remote_book_to_domain(rb, true))
                        .collect();
                    let count = books.len();
                    let persist_res = shared
                        .db
                        .run(move |store| -> anyhow::Result<()> {
                            if !books.is_empty() {
                                store.upsert_books(&books)?;
                            }
                            Ok(())
                        })
                        .await;
                    match persist_res {
                        Ok(Ok(())) => {
                            shared.emit(Action::BackendShelfSynced { book_count: count });
                        }
                        _ => {
                            shared.emit(Action::BackendError {
                                message: crate::i18n::text("sync_failed"),
                            });
                        }
                    }
                }
                Err(err) => {
                    shared.emit(Action::BackendError {
                        message: format_source_error(&err),
                    });
                }
            }
        });
    }

    /// Execute an online WeRead bookstore search asynchronously, aborting any
    /// superseded in-flight search request via `AbortHandle`.
    pub fn search_remote(&self, query: String) {
        if self.inner.offline || query.trim().is_empty() {
            return;
        }
        let Ok(handle) = self.inner.runtime.handle() else {
            return;
        };
        let shared = Arc::clone(&self.inner);
        let join = handle.spawn(async move {
            let Ok(client) = shared.authenticated_client() else {
                return;
            };
            if let Ok(remote_books) = client.search(&query).await {
                shared.persist_updated_session(&client);
                let domain_books: Vec<Book> = remote_books
                    .iter()
                    .map(|rb| remote_book_to_domain(rb, false))
                    .collect();
                let meta: Vec<BookMetadata> =
                    domain_books.iter().map(BookMetadata::from).collect();
                let to_cache = domain_books;
                let _ = shared
                    .db
                    .run(move |store| {
                        for b in &to_cache {
                            if !store.book_exists(&b.id).unwrap_or(false) {
                                let _ = store.upsert_book(b);
                            }
                        }
                    })
                    .await;
                shared.emit(Action::BackendSearchResults { query, books: meta });
            }
        });
        replace_abort_slot(&self.inner.search_abort, Some(join.abort_handle()));
    }

    /// Fetch remote metadata, table of contents, and cloud reading position for
    /// `book_id` asynchronously, aborting any superseded book detail request.
    pub fn fetch_book_detail(&self, book_id: String) {
        if self.inner.offline || book_id.starts_with("demo-") || book_id.starts_with("local:") {
            return;
        }
        let Ok(handle) = self.inner.runtime.handle() else {
            return;
        };
        let shared = Arc::clone(&self.inner);
        let join = handle.spawn(async move {
            let Ok(client) = shared.authenticated_client() else {
                return;
            };
            let info = client.book_info(&book_id).await.ok();
            let catalog = client.catalog(&book_id).await.ok();
            let remote_pos = client.progress(&book_id).await.ok();
            shared.persist_updated_session(&client);

            if info.is_none() && catalog.is_none() && remote_pos.is_none() {
                return;
            }
            let id_for_db = book_id.clone();
            let _ = shared
                .db
                .run(move |store| {
                    if let Some(rb) = info {
                        let existing_shelf = store
                            .book_on_shelf(&id_for_db)
                            .ok()
                            .flatten()
                            .unwrap_or(false);
                        let mut book = remote_book_to_domain(&rb, existing_shelf);
                        if let Some(ref cat) = catalog
                            && book.total_chapters == 0
                        {
                            book.total_chapters = cat.len() as u32;
                        }
                        let _ = store.upsert_book(&book);
                    }
                    if let Some(cat) = catalog {
                        let chapters: Vec<Chapter> = cat
                            .iter()
                            .map(|rc| remote_chapter_to_domain(&id_for_db, rc))
                            .collect();
                        let _ = store.replace_catalog(&id_for_db, &chapters);
                    }
                    if let Some(pos) = remote_pos {
                        let domain_pos = crate::domain::ReadingPosition {
                            book_id: id_for_db.clone(),
                            chapter_index: pos.chapter_index,
                            char_offset: pos.chapter_offset,
                            updated_at: pos.updated_at,
                            device: pos.device,
                        };
                        let _ = store.save_position(&domain_pos);
                    }
                })
                .await;

            shared.emit(Action::BackendBookDetailReady { book_id });
        });
        replace_abort_slot(&self.inner.detail_abort, Some(join.abort_handle()));
    }

    /// Download a chapter body (plain text + optional rich HTML) asynchronously
    /// while reusing persisted per-book [`ChapterReadHints`] so sequential
    /// chapter turns avoid redundant `e_0` probes before falling back to `t_0`/`t_1`.
    pub fn fetch_chapter(&self, book_id: String, chapter_index: u32, chapter_uid: String) {
        if self.inner.offline
            || book_id.starts_with("demo-")
            || book_id.starts_with("local:")
            || chapter_uid.is_empty()
        {
            return;
        }
        {
            let mut inflight = self
                .inner
                .inflight_chapters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !inflight.insert((book_id.clone(), chapter_index)) {
                return;
            }
        }
        let Ok(handle) = self.inner.runtime.handle() else {
            self.inner
                .inflight_chapters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&(book_id, chapter_index));
            return;
        };
        let shared = Arc::clone(&self.inner);
        let join = handle.spawn(async move {
            let mut hints = shared.get_book_hints(&book_id);
            let result = async {
                let client = shared.authenticated_client()?;
                let content = client
                    .chapter_with_hints(&book_id, &chapter_uid, &mut hints)
                    .await?;
                shared.persist_updated_session(&client);
                Ok::<_, SourceError>(content)
            }
            .await;

            shared.save_book_hints(&book_id, hints);
            shared
                .inflight_chapters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&(book_id.clone(), chapter_index));

            match result {
                Ok(content) => {
                    let plain = content.plain_text.clone();
                    let html = content.html.clone();
                    let bid = book_id.clone();
                    let _ = shared
                        .db
                        .run(move |store| {
                            let _ = store.cache_chapter_body(&bid, chapter_index, &plain);
                        })
                        .await;
                    if !html.trim().is_empty() {
                        let data_dir = shared.data_dir.clone();
                        let bid_html = book_id.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            let html_path = chapter_html_path(&data_dir, &bid_html, chapter_index);
                            if let Some(parent) = html_path.parent() {
                                let _ = fs::create_dir_all(parent);
                            }
                            let _ = fs::write(&html_path, html.as_bytes());
                        })
                        .await;
                    }
                    shared.emit(Action::BackendChapterReady {
                        book_id,
                        chapter_index,
                    });
                }
                Err(err) => {
                    shared.emit(Action::BackendError {
                        message: format_source_error(&err),
                    });
                }
            }
        });
        replace_abort_slot(&self.inner.chapter_abort, Some(join.abort_handle()));
    }

    /// Fetch and decode inline chapter illustration resources off the UI thread
    /// via `client.chapter_resource(...)` and `kindle-imaging`.
    pub fn fetch_chapter_images(
        &self,
        book_id: String,
        chapter_index: u32,
        anchors: Vec<InlineImageAnchor>,
    ) {
        if self.inner.offline
            || book_id.starts_with("demo-")
            || book_id.starts_with("local:")
            || anchors.is_empty()
        {
            return;
        }
        let Ok(handle) = self.inner.runtime.handle() else {
            return;
        };
        let referer = format!("https://weread.qq.com/web/reader/{book_id}");
        for anchor in anchors.into_iter().take(MAX_INLINE_IMAGES_PER_CHAPTER) {
            if !anchor.url.starts_with("https://") {
                continue;
            }
            let key = (book_id.clone(), chapter_index, anchor.image_id.clone());
            {
                let mut inflight = self
                    .inner
                    .inflight_inline_images
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !inflight.insert(key.clone()) {
                    continue;
                }
            }
            let shared = Arc::clone(&self.inner);
            let bid = book_id.clone();
            let referer_clone = referer.clone();
            handle.spawn(async move {
                let fetched = async {
                    let client = shared.authenticated_client()?;
                    client
                        .chapter_resource(&anchor.url, &referer_clone, MAX_INLINE_IMAGE_BYTES)
                        .await
                }
                .await;

                shared
                    .inflight_inline_images
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&key);

                let Ok(bytes) = fetched else {
                    return;
                };
                if bytes.is_empty() {
                    return;
                }
                let generation = shared.next_image_generation();
                let max_w = anchor.width_px.clamp(160, 640);
                let max_h = anchor.height_px.clamp(120, 480);
                if let Ok(Some(image)) = tokio::task::spawn_blocking(move || {
                    decode_gray_image_off_thread(&bytes, max_w, max_h, generation)
                })
                .await
                {
                    shared.emit(Action::BackendInlineImageReady {
                        book_id: bid,
                        chapter_index,
                        image_id: anchor.image_id,
                        image,
                    });
                }
            });
        }
    }

    /// Pre-read and pre-parse a neighboring chapter (including HTML sidecars)
    /// completely off the UI thread so `ChapterPrelayoutWorker` can paginate
    /// HTML chapters in the background too!
    pub fn preparse_neighbor_chapter(
        &self,
        book_id: String,
        chapter_index: u32,
        secondary: Gray,
        pale: Gray,
        muted: Gray,
    ) {
        let Ok(handle) = self.inner.runtime.handle() else {
            return;
        };
        let shared = Arc::clone(&self.inner);
        handle.spawn(async move {
            let bid_db = book_id.clone();
            let plain_opt = shared
                .db
                .run(move |store| store.chapter_body(&bid_db, chapter_index).ok().flatten())
                .await
                .ok()
                .flatten();
            let Some(plain) = plain_opt.filter(|s| !s.trim().is_empty()) else {
                return;
            };
            let data_dir = shared.data_dir.clone();
            let bid_html = book_id.clone();
            let parsed = tokio::task::spawn_blocking(move || {
                let html = fs::read_to_string(chapter_html_path(&data_dir, &bid_html, chapter_index))
                    .ok()
                    .filter(|h| !h.trim().is_empty());
                parse_chapter_content_with_colors(
                    html.as_deref(),
                    &plain,
                    secondary,
                    pale,
                    muted,
                )
            })
            .await;
            if let Ok(content) = parsed {
                shared.emit(Action::BackendNeighborParsed {
                    book_id,
                    chapter_index,
                    content,
                });
            }
        });
    }

    /// Pull cloud highlights (`underlines`) and reader `thoughts` for a chapter
    /// and persist them into local SQLite.
    pub fn sync_chapter_social(&self, book_id: String, chapter_index: u32, chapter_uid: String) {
        if self.inner.offline
            || book_id.starts_with("demo-")
            || book_id.starts_with("local:")
            || chapter_uid.is_empty()
        {
            return;
        }
        let Ok(handle) = self.inner.runtime.handle() else {
            return;
        };
        let shared = Arc::clone(&self.inner);
        let join = handle.spawn(async move {
            let Ok(client) = shared.authenticated_client() else {
                return;
            };
            if !client.session().has_api_key() {
                return;
            }
            let Ok(underlines) = client.underlines(&book_id, &chapter_uid).await else {
                return;
            };
            let ranges: Vec<String> = underlines
                .iter()
                .filter(|u| u.thoughts > 0 && !u.range.is_empty())
                .map(|u| u.range.clone())
                .take(30)
                .collect();
            let thoughts = if ranges.is_empty() {
                Vec::new()
            } else {
                client
                    .thoughts(&book_id, &chapter_uid, &ranges)
                    .await
                    .unwrap_or_default()
            };
            shared.persist_updated_session(&client);

            let now = Utc::now().timestamp();
            let mut annotations: Vec<Annotation> = Vec::new();
            for (idx, ul) in underlines.iter().take(64).enumerate() {
                if ul.text.trim().is_empty() {
                    continue;
                }
                let (start, end) = parse_underline_range(&ul.range, idx);
                let safe_range: String = ul
                    .range
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
                    .take(32)
                    .collect();
                let id = format!("cloud-ul-{book_id}-{chapter_index}-{safe_range}-{idx}");
                let note = thoughts
                    .get(idx)
                    .map(|t| t.text.clone())
                    .unwrap_or_default();
                annotations.push(Annotation {
                    id,
                    book_id: book_id.clone(),
                    chapter_index,
                    start,
                    end,
                    quote: ul.text.clone(),
                    note,
                    created_at: now,
                });
            }
            let count = annotations.len();
            if count > 0 {
                let _ = shared
                    .db
                    .run(move |store| {
                        for ann in &annotations {
                            let _ = store.save_annotation(ann);
                        }
                    })
                    .await;
            }
            shared.emit(Action::BackendAnnotationsSynced {
                book_id,
                chapter_index,
                count,
            });
        });
        replace_abort_slot(&self.inner.social_abort, Some(join.abort_handle()));
    }

    /// Pull cloud reading statistics (`client.statistics`) and persist daily
    /// reading sessions into local SQLite via `BackendDb`.
    pub fn sync_statistics(&self) {
        if self.inner.offline {
            return;
        }
        let Ok(handle) = self.inner.runtime.handle() else {
            return;
        };
        let shared = Arc::clone(&self.inner);
        handle.spawn(async move {
            let Ok(client) = shared.authenticated_client() else {
                return;
            };
            if !client.session().has_api_key() {
                return;
            }
            let Ok(stats) = client.statistics(StatisticsPeriod::Week, None).await else {
                return;
            };
            shared.persist_updated_session(&client);

            let mut sessions = Vec::new();
            for (day_key, seconds) in &stats.daily_seconds {
                if *seconds == 0 {
                    continue;
                }
                let started_at = NaiveDate::parse_from_str(day_key, "%Y-%m-%d")
                    .ok()
                    .and_then(|d| d.and_hms_opt(12, 0, 0))
                    .map(|dt| dt.and_utc().timestamp())
                    .unwrap_or_else(|| Utc::now().timestamp() - (*seconds as i64));
                let ended_at = started_at.saturating_add((*seconds).min(86_400) as i64);
                let safe_day: String = day_key
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
                    .take(24)
                    .collect();
                sessions.push(ReadingSession {
                    id: format!("cloud-day-{safe_day}"),
                    book_id: "cloud-summary".to_owned(),
                    started_at,
                    ended_at,
                    seconds: (*seconds).min(86_400),
                });
            }
            if !sessions.is_empty() {
                let _ = shared
                    .db
                    .run(move |store| {
                        for sess in &sessions {
                            let _ = store.record_session(sess);
                        }
                    })
                    .await;
            }
            shared.emit(Action::BackendStatisticsSynced);
        });
    }

    /// Best-effort asynchronous reading progress upload to WeRead cloud with
    /// real active `elapsed_seconds`.
    pub fn upload_progress(
        &self,
        book_id: String,
        chapter_uid: String,
        chapter_index: u32,
        char_offset: u32,
        progress_pct: u32,
        elapsed_seconds: u32,
    ) {
        if self.inner.offline
            || book_id.starts_with("demo-")
            || book_id.starts_with("local:")
            || chapter_uid.is_empty()
        {
            return;
        }
        let Ok(handle) = self.inner.runtime.handle() else {
            return;
        };
        let shared = Arc::clone(&self.inner);
        handle.spawn(async move {
            let Ok(client) = shared.authenticated_client() else {
                return;
            };
            let pos = SourceReadingPosition {
                chapter_uid,
                chapter_index,
                chapter_offset: char_offset,
                progress: progress_pct.min(100),
                summary: String::new(),
                updated_at: Utc::now().timestamp(),
                device: "kindle-eink".to_owned(),
            };
            if client
                .report_progress(&book_id, &pos, elapsed_seconds)
                .await
                .is_ok()
            {
                shared.persist_updated_session(&client);
            }
        });
    }

    /// Load a cached cover from disk (`FileCache` / local path) or download,
    /// decode, resize, and persist as `WRG8` completely off the UI thread.
    pub fn load_or_fetch_cover(&self, book_id: String, cover_url: String) {
        {
            let mut inflight = self
                .inner
                .inflight_covers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !inflight.insert(book_id.clone()) {
                return;
            }
        }
        let Ok(handle) = self.inner.runtime.handle() else {
            self.inner
                .inflight_covers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&book_id);
            return;
        };
        let shared = Arc::clone(&self.inner);
        handle.spawn(async move {
            let covers_dir = shared.data_dir.join("covers");
            let bid_disk = book_id.clone();
            let url_disk = cover_url.clone();
            let gen_disk = shared.next_image_generation();
            let from_disk = tokio::task::spawn_blocking(move || {
                load_cached_cover_off_thread(&covers_dir, &bid_disk, &url_disk, gen_disk)
            })
            .await
            .ok()
            .flatten();

            if let Some(image) = from_disk {
                shared
                    .inflight_covers
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&book_id);
                shared.emit(Action::BackendCoverReady { book_id, image });
                return;
            }

            let can_fetch_remote = !shared.offline
                && (cover_url.starts_with("http://") || cover_url.starts_with("https://"));
            let prepared = if can_fetch_remote {
                let fetched = async {
                    let client = shared.public_client()?;
                    client
                        .public_image(&cover_url, MAX_COVER_DOWNLOAD_BYTES)
                        .await
                }
                .await;
                match fetched {
                    Ok(bytes) if !bytes.is_empty() => {
                        let covers_dir = shared.data_dir.join("covers");
                        let bid_prep = book_id.clone();
                        let gen_net = shared.next_image_generation();
                        tokio::task::spawn_blocking(move || {
                            prepare_and_cache_cover_off_thread(&covers_dir, &bid_prep, &bytes, gen_net)
                        })
                        .await
                        .ok()
                        .flatten()
                    }
                    _ => None,
                }
            } else {
                None
            };

            shared
                .inflight_covers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&book_id);

            if let Some(image) = prepared {
                shared.emit(Action::BackendCoverReady { book_id, image });
            } else {
                shared.emit(Action::BackendCoverMissing { book_id });
            }
        });
    }

    /// Alias kept for direct remote cover fetches (runs decode + WRG8 off UI thread).
    pub fn fetch_cover(&self, book_id: String, cover_url: String) {
        self.load_or_fetch_cover(book_id, cover_url);
    }
}

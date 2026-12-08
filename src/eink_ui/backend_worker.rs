//! Non-blocking asynchronous WeRead online backend bridge.
//!
//! Spawns a lightweight 2-worker `tokio` runtime lazily on the first real
//! online request (zero threads or TLS initialization before Frame #1), runs
//! QR login + polling, bookshelf sync, search, book detail/catalog fetch,
//! chapter download, progress upload, and cover download off the UI thread,
//! and pushes completion [`Action`] events back into `EventLoopCore` via
//! `kindle_eink_ui::AppProxy` (zero polling).

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kindle_eink_ui::AppProxy;

use crate::domain::{Book, BookMetadata, Chapter, ContentStatus};
use crate::jobs::LazyTokioRuntime;
use crate::session::SessionFile;
use crate::source::{
    AuthSession, LoginFlow, QrLoginState, ReadingPosition as SourceReadingPosition, RemoteBook,
    RemoteChapter, SourceError, WeReadClient,
};
use crate::store::Store;

use super::Action;

const MAX_COVER_DOWNLOAD_BYTES: usize = 2 * 1024 * 1024;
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
    if !session.account_name.is_empty() {
        format!("{} ({})", session.account_name, session.user_vid)
    } else if !session.user_vid.is_empty() {
        format!("VID {}", session.user_vid)
    } else {
        crate::i18n::text("account")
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

struct SharedBackend {
    data_dir: PathBuf,
    db_path: PathBuf,
    offline: bool,
    runtime: Arc<LazyTokioRuntime>,
    proxy: Mutex<Option<AppProxy<Action>>>,
    fallback_queue: Mutex<VecDeque<Action>>,
    session: Mutex<Option<AuthSession>>,
    client: Mutex<Option<Arc<WeReadClient>>>,
    anonymous_client: Mutex<Option<Arc<WeReadClient>>>,
    login_flow: Mutex<Option<LoginFlow>>,
    login_generation: AtomicU64,
    inflight_covers: Mutex<HashSet<String>>,
    inflight_chapters: Mutex<HashSet<(String, u32)>>,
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
                db_path,
                offline,
                runtime: Arc::new(LazyTokioRuntime::new()),
                proxy: Mutex::new(None),
                fallback_queue: Mutex::new(VecDeque::new()),
                session: Mutex::new(initial_session),
                client: Mutex::new(None),
                anonymous_client: Mutex::new(None),
                login_flow: Mutex::new(None),
                login_generation: AtomicU64::new(0),
                inflight_covers: Mutex::new(HashSet::new()),
                inflight_chapters: Mutex::new(HashSet::new()),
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

    /// Return `true` when an authenticated WeRead session is configured.
    pub fn is_authenticated(&self) -> bool {
        self.inner
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(AuthSession::is_configured)
    }

    /// Return `true` if the worker was started in offline mode.
    pub fn is_offline(&self) -> bool {
        self.inner.offline
    }

    /// Cancel any active QR login exchange.
    pub fn cancel_qr_login(&self) {
        self.inner.login_generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(guard) = self.inner.login_flow.lock()
            && let Some(flow) = guard.as_ref()
        {
            flow.cancel();
        }
    }

    /// Start a real WeRead QR login flow (`LoginFlow::begin`) and continuously
    /// poll `LoginFlow::poll` in the background until confirmed, expired, or
    /// cancelled. Falls back gracefully with an error action when offline.
    pub fn start_qr_login(&self) -> u64 {
        let generation = self.inner.login_generation.fetch_add(1, Ordering::SeqCst) + 1;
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
        handle.spawn(async move {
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
                        shared.emit(Action::BackendQrStatus {
                            generation,
                            status: crate::i18n::text("login_confirmed"),
                        });
                    }
                    Ok(QrLoginState::Expired) => {
                        shared.emit(Action::BackendQrExpired { generation });
                        return;
                    }
                    Ok(QrLoginState::CodeMismatch) => {
                        shared.emit(Action::BackendQrError {
                            generation,
                            message: crate::i18n::text("login_code_mismatch"),
                        });
                        return;
                    }
                    Ok(QrLoginState::Authenticated(session)) => {
                        let label = format_account_label(&session);
                        if let Err(err) = SessionFile::new(&shared.data_dir).save(&session) {
                            shared.emit(Action::BackendQrError {
                                generation,
                                message: format!("Save session failed: {err}"),
                            });
                            return;
                        }
                        if let Err(err) = shared.set_session(session) {
                            shared.emit(Action::BackendQrError {
                                generation,
                                message: format_source_error(&err),
                            });
                            return;
                        }
                        shared.emit(Action::BackendLoginSucceeded {
                            account_label: label,
                        });
                        worker_clone.sync_shelf();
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
        generation
    }

    /// Synchronize the authenticated user's WeRead bookshelf into SQLite off
    /// the UI thread.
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
                    let db_path = shared.db_path.clone();
                    let persist_res = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                        let store = Store::open(&db_path)?;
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

    /// Execute an online WeRead bookstore search asynchronously.
    pub fn search_remote(&self, query: String) {
        if self.inner.offline || query.trim().is_empty() {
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
            if let Ok(remote_books) = client.search(&query).await {
                shared.persist_updated_session(&client);
                let domain_books: Vec<Book> = remote_books
                    .iter()
                    .map(|rb| remote_book_to_domain(rb, false))
                    .collect();
                let meta: Vec<BookMetadata> =
                    domain_books.iter().map(BookMetadata::from).collect();
                let db_path = shared.db_path.clone();
                let to_cache = domain_books;
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(store) = Store::open(&db_path) {
                        for b in &to_cache {
                            if !store.book_exists(&b.id).unwrap_or(false) {
                                let _ = store.upsert_book(b);
                            }
                        }
                    }
                })
                .await;
                shared.emit(Action::BackendSearchResults { query, books: meta });
            }
        });
    }

    /// Fetch remote metadata, table of contents, and cloud reading position for
    /// `book_id` asynchronously and persist them into SQLite.
    pub fn fetch_book_detail(&self, book_id: String) {
        if self.inner.offline || book_id.starts_with("demo-") || book_id.starts_with("local:") {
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
            let info = client.book_info(&book_id).await.ok();
            let catalog = client.catalog(&book_id).await.ok();
            let remote_pos = client.progress(&book_id).await.ok();
            shared.persist_updated_session(&client);

            if info.is_none() && catalog.is_none() && remote_pos.is_none() {
                return;
            }
            let db_path = shared.db_path.clone();
            let id_for_db = book_id.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let Ok(store) = Store::open(&db_path) else {
                    return;
                };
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
    }

    /// Download a chapter body (plain text + optional rich HTML) asynchronously
    /// and persist both to local cache before notifying the UI thread.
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
        handle.spawn(async move {
            let result = async {
                let client = shared.authenticated_client()?;
                let content = client.chapter(&book_id, &chapter_uid).await?;
                shared.persist_updated_session(&client);
                Ok::<_, SourceError>(content)
            }
            .await;

            shared
                .inflight_chapters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&(book_id.clone(), chapter_index));

            match result {
                Ok(content) => {
                    let plain = content.plain_text.clone();
                    let html = content.html.clone();
                    let db_path = shared.db_path.clone();
                    let data_dir = shared.data_dir.clone();
                    let bid = book_id.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Ok(store) = Store::open(&db_path) {
                            let _ = store.cache_chapter_body(&bid, chapter_index, &plain);
                        }
                        if !html.trim().is_empty() {
                            let html_path = chapter_html_path(&data_dir, &bid, chapter_index);
                            if let Some(parent) = html_path.parent() {
                                let _ = fs::create_dir_all(parent);
                            }
                            let _ = fs::write(&html_path, html.as_bytes());
                        }
                    })
                    .await;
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
    }

    /// Best-effort asynchronous reading progress upload to WeRead cloud.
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
                updated_at: chrono::Utc::now().timestamp(),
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

    /// Download a remote cover image asynchronously (deduplicated per `book_id`).
    pub fn fetch_cover(&self, book_id: String, cover_url: String) {
        if self.inner.offline
            || cover_url.is_empty()
            || (!cover_url.starts_with("http://") && !cover_url.starts_with("https://"))
        {
            return;
        }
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
            let fetched = async {
                let client = shared.public_client()?;
                client
                    .public_image(&cover_url, MAX_COVER_DOWNLOAD_BYTES)
                    .await
            }
            .await;

            shared
                .inflight_covers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&book_id);

            if let Ok(bytes) = fetched
                && !bytes.is_empty()
            {
                shared.emit(Action::BackendCoverReady { book_id, bytes });
            }
        });
    }
}

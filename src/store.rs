//! Clean, single-writer SQLite repository for `weread` books, chapters,
//! reading positions, annotations, bookmarks, sessions, settings, and search
//! history.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Serialize, de::DeserializeOwned};

use crate::domain::{
    Annotation, Book, BookMetadata, Bookmark, Chapter, ContentStatus, ReadingPosition,
    ReadingSession, StorageSummary,
};

const MAX_SETTING_BYTES: usize = 8 * 1024 * 1024;
const MAX_SEARCH_QUERY_BYTES: usize = 32 * 1024;
const MAX_RECENT_QUERIES: usize = 20;
const ORPHANED_CHAPTER_INDEX: u32 = u32::MAX;

pub struct Store {
    connection: Connection,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub struct StoredSettingReadLimits {
    pub max_bytes: usize,
}

#[cfg(test)]
impl Default for StoredSettingReadLimits {
    fn default() -> Self {
        Self {
            max_bytes: MAX_SETTING_BYTES,
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub struct StoredSettingTextMetadata {
    pub encoded_bytes: usize,
    pub utf8_bytes_upper: usize,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if path != Path::new(":memory:")
            && let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).context("create metadata directory")?;
        }

        let mut connection = Connection::open(path).context("open metadata database")?;
        let policy = kindle_hw::sqlite_pragma::SqliteOpenPolicy::for_path(path);
        connection.busy_timeout(Duration::from_millis(u64::from(policy.busy_timeout_ms)))?;
        let current_journal: String =
            connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        connection.execute_batch(
            &policy.pragma_batch_sql_for_current_journal_mode(Some(&current_journal)),
        )?;
        initialize_schema(&mut connection)?;
        // Recover any interrupted `running` download tasks on startup.
        let _ = connection.execute(
            "UPDATE download_tasks SET status = 'paused' WHERE status = 'running'",
            [],
        );

        #[cfg(unix)]
        if path != Path::new(":memory:") {
            use std::os::unix::fs::PermissionsExt;
            let current_mode = fs::metadata(path)
                .map(|meta| meta.permissions().mode() & 0o777)
                .unwrap_or(0);
            if current_mode != 0o600
                && let Err(err) = fs::set_permissions(path, fs::Permissions::from_mode(0o600))
                && !kindle_hw::storage_io::is_fat_permission_error(&err)
            {
                return Err(err.into());
            }
        }

        Ok(Self { connection })
    }

    pub fn upsert_book(&self, book: &Book) -> Result<()> {
        validate_identifier(&book.id)?;
        validate_progress(book.progress)?;
        let tx = self.connection.unchecked_transaction()?;
        upsert_book_on(&tx, book)?;
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_books(&self, books: &[Book]) -> Result<()> {
        if books.is_empty() {
            return Ok(());
        }
        let tx = self.connection.unchecked_transaction()?;
        for book in books {
            validate_identifier(&book.id)?;
            validate_progress(book.progress)?;
            upsert_book_on(&tx, book)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn books(&self) -> Result<Vec<Book>> {
        let mut stmt = self
            .connection
            .prepare("SELECT * FROM books ORDER BY rowid")?;
        let rows = stmt.query_map([], read_book)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn book_metadata(&self) -> Result<Vec<BookMetadata>> {
        let mut stmt = self.connection.prepare(
            "SELECT id, title, author, category, cover_url, source, progress,
                    total_chapters, cached_chapters, updated, finished, on_shelf
             FROM books ORDER BY rowid",
        )?;
        let rows = stmt.query_map([], read_book_metadata)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn book(&self, id: &str) -> Result<Option<Book>> {
        Ok(self
            .connection
            .query_row("SELECT * FROM books WHERE id = ?1", [id], read_book)
            .optional()?)
    }

    pub fn book_exists(&self, id: &str) -> Result<bool> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM books WHERE id = ?1)",
            [id],
            |row| row.get(0),
        )?)
    }

    pub fn book_on_shelf(&self, id: &str) -> Result<Option<bool>> {
        Ok(self
            .connection
            .query_row(
                "SELECT on_shelf FROM books WHERE id = ?1",
                [id],
                |row| row.get::<_, bool>(0),
            )
            .optional()?)
    }

    pub fn set_on_shelf(&self, id: &str, on_shelf: bool) -> Result<()> {
        validate_identifier(id)?;
        ensure!(
            self.connection.execute(
                "UPDATE books SET on_shelf = ?2 WHERE id = ?1",
                params![id, on_shelf]
            )? > 0,
            "book does not exist"
        );
        Ok(())
    }

    pub fn search_book_metadata(&self, query: &str, shelf_only: bool) -> Result<Vec<BookMetadata>> {
        let trimmed = query.trim();
        ensure!(
            trimmed.len() <= MAX_SEARCH_QUERY_BYTES,
            "search query exceeds limit"
        );
        let needle = trimmed.to_lowercase();
        let books = self.book_metadata()?;
        let mut out = Vec::with_capacity(books.len());
        for book in books {
            if shelf_only && !book.on_shelf {
                continue;
            }
            if needle.is_empty()
                || book.title.to_lowercase().contains(&needle)
                || book.author.to_lowercase().contains(&needle)
                || book.category.to_lowercase().contains(&needle)
            {
                out.push(book);
            }
        }
        Ok(out)
    }

    pub fn upsert_chapters(&self, chapters: &[Chapter]) -> Result<()> {
        if chapters.is_empty() {
            return Ok(());
        }
        let tx = self.connection.unchecked_transaction()?;
        let mut affected: HashSet<&str> = HashSet::new();
        for chapter in chapters {
            validate_identifier(&chapter.book_id)?;
            validate_identifier(&chapter.id)?;
            if let Some(body) = &chapter.body {
                ensure!(
                    !body.trim().is_empty(),
                    "empty chapter body is not a cache entry"
                );
            }
            let status = chapter.content_status.as_str();
            tx.execute(
                "INSERT INTO chapters (book_id, chapter_index, source_id, title, body, content_status, content_account_key)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(book_id, chapter_index) DO UPDATE SET
                   source_id = excluded.source_id,
                   title = excluded.title,
                   body = COALESCE(excluded.body, chapters.body),
                   content_status = CASE WHEN excluded.body IS NOT NULL THEN excluded.content_status ELSE chapters.content_status END,
                   content_account_key = CASE WHEN excluded.body IS NOT NULL THEN excluded.content_account_key ELSE chapters.content_account_key END",
                params![
                    chapter.book_id,
                    chapter.index,
                    chapter.id,
                    chapter.title,
                    chapter.body,
                    status,
                    chapter.content_account_key
                ],
            )?;
            affected.insert(chapter.book_id.as_str());
        }
        for book_id in affected {
            refresh_book_chapter_counts_on(&tx, book_id)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Atomically replace a book's chapter catalog by stable chapter UID,
    /// preserving any already-cached bodies and remapping reading position,
    /// annotations, and bookmarks when chapter indices shift.
    pub fn replace_catalog(&self, book_id: &str, chapters: &[Chapter]) -> Result<()> {
        validate_identifier(book_id)?;
        let mut new_indices: HashMap<&str, u32> = HashMap::with_capacity(chapters.len());
        let mut seen_indices: HashSet<u32> = HashSet::with_capacity(chapters.len());
        for chapter in chapters {
            validate_identifier(&chapter.id)?;
            ensure!(
                chapter.book_id == book_id,
                "catalog contains a chapter from another book"
            );
            ensure!(
                new_indices.insert(chapter.id.as_str(), chapter.index).is_none(),
                "catalog contains duplicate chapter UIDs"
            );
            ensure!(
                seen_indices.insert(chapter.index),
                "catalog contains duplicate chapter indices"
            );
            ensure!(
                (chapter.index as usize) < chapters.len(),
                "catalog indices must be contiguous and zero-based"
            );
            if let Some(body) = &chapter.body {
                ensure!(
                    !body.trim().is_empty(),
                    "empty chapter body is not a cache entry"
                );
            }
        }

        let tx = self.connection.unchecked_transaction()?;
        ensure!(
            tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM books WHERE id = ?1)",
                [book_id],
                |row| row.get::<_, bool>(0),
            )?,
            "book does not exist"
        );
        let is_local: bool = tx.query_row(
            "SELECT source <> 'weread' FROM books WHERE id = ?1",
            [book_id],
            |row| row.get(0),
        )?;

        // Snapshot existing chapters keyed by source_id so cached text survives reordering.
        let mut prev_by_uid: HashMap<String, (u32, Option<String>, String, String)> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT chapter_index, source_id, body, content_status, content_account_key
                 FROM chapters WHERE book_id = ?1",
            )?;
            let rows = stmt.query_map([book_id], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?;
            for row in rows {
                let (idx, uid, body, status, acct) = row?;
                prev_by_uid.insert(uid, (idx, body, status, acct));
            }
        }

        // Compute old_index -> new_index mapping for remapping marks & position.
        let mut index_remap: HashMap<u32, u32> = HashMap::new();
        for (uid, (old_idx, _, _, _)) in &prev_by_uid {
            let mapped = new_indices
                .get(uid.as_str())
                .copied()
                .unwrap_or(ORPHANED_CHAPTER_INDEX);
            if mapped != *old_idx {
                index_remap.insert(*old_idx, mapped);
            }
        }

        tx.execute("DELETE FROM chapters WHERE book_id = ?1", [book_id])?;
        for chapter in chapters {
            let (body, status, acct) = if let Some((_, prev_body, prev_status, prev_acct)) =
                prev_by_uid.get(&chapter.id)
            {
                if prev_body.is_some() {
                    (
                        prev_body.as_deref(),
                        prev_status.as_str(),
                        prev_acct.as_str(),
                    )
                } else {
                    let st = if chapter.body.is_some() && is_local {
                        ContentStatus::Full.as_str()
                    } else {
                        chapter.content_status.as_str()
                    };
                    (
                        chapter.body.as_deref(),
                        st,
                        chapter.content_account_key.as_str(),
                    )
                }
            } else {
                let st = if chapter.body.is_some() && is_local {
                    ContentStatus::Full.as_str()
                } else {
                    chapter.content_status.as_str()
                };
                (
                    chapter.body.as_deref(),
                    st,
                    chapter.content_account_key.as_str(),
                )
            };
            tx.execute(
                "INSERT INTO chapters (book_id, chapter_index, source_id, title, body, content_status, content_account_key)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![book_id, chapter.index, chapter.id, chapter.title, body, status, acct],
            )?;
        }

        if !index_remap.is_empty() {
            remap_chapter_indices_on(&tx, book_id, &index_remap)?;
        }

        refresh_book_chapter_counts_on(&tx, book_id)?;
        tx.commit()?;
        Ok(())
    }

    pub fn chapters(&self, book_id: &str) -> Result<Vec<Chapter>> {
        let mut stmt = self.connection.prepare(
            "SELECT book_id, chapter_index, source_id, title, body, content_status, content_account_key
             FROM chapters WHERE book_id = ?1 ORDER BY chapter_index",
        )?;
        let rows = stmt.query_map([book_id], read_chapter)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Return chapter headers without projecting `body` text from SQLite.
    pub fn chapter_metadata(&self, book_id: &str) -> Result<Vec<Chapter>> {
        let mut stmt = self.connection.prepare(
            "SELECT book_id, chapter_index, source_id, title,
                    (content_status = 'full' AND length(trim(COALESCE(body, ''))) > 0) AS is_cached,
                    content_status, content_account_key
             FROM chapters WHERE book_id = ?1 ORDER BY chapter_index",
        )?;
        let rows = stmt.query_map([book_id], |row| {
            let status_raw: String = row.get("content_status")?;
            let content_status = ContentStatus::parse(&status_raw).unwrap_or(ContentStatus::Unknown);
            Ok(Chapter {
                id: row.get("source_id")?,
                book_id: row.get("book_id")?,
                index: row.get("chapter_index")?,
                title: row.get("title")?,
                cached: row.get::<_, bool>("is_cached")?,
                body: None,
                content_status,
                content_account_key: row.get("content_account_key")?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn chapter_title(&self, book_id: &str, index: u32) -> Result<Option<String>> {
        Ok(self
            .connection
            .query_row(
                "SELECT title FROM chapters WHERE book_id = ?1 AND chapter_index = ?2",
                params![book_id, index],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn chapter_uid(&self, book_id: &str, chapter_index: u32) -> Result<Option<String>> {
        Ok(self
            .connection
            .query_row(
                "SELECT source_id FROM chapters WHERE book_id = ?1 AND chapter_index = ?2",
                params![book_id, chapter_index],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn chapter_body(&self, book_id: &str, index: u32) -> Result<Option<String>> {
        let body: Option<Option<String>> = self
            .connection
            .query_row(
                "SELECT body FROM chapters WHERE book_id = ?1 AND chapter_index = ?2",
                params![book_id, index],
                |row| row.get(0),
            )
            .optional()?;
        Ok(body.flatten())
    }

    /// Persist a non-empty chapter body and update `books.cached_chapters` atomically.
    pub fn cache_chapter_body(&self, book_id: &str, index: u32, body: &str) -> Result<()> {
        ensure!(
            !body.trim().is_empty(),
            "empty chapter body is not a completed download"
        );
        let tx = self.connection.unchecked_transaction()?;
        let source: String = tx.query_row(
            "SELECT b.source FROM chapters AS c JOIN books AS b ON b.id = c.book_id
             WHERE c.book_id = ?1 AND c.chapter_index = ?2",
            params![book_id, index],
            |row| row.get(0),
        )?;
        let status = if source == "weread" { "unknown" } else { "full" };
        ensure!(
            tx.execute(
                "UPDATE chapters SET body = ?3, content_status = ?4, content_account_key = ''
                 WHERE book_id = ?1 AND chapter_index = ?2",
                params![book_id, index, body, status],
            )? > 0,
            "chapter does not exist"
        );
        refresh_book_chapter_counts_on(&tx, book_id)?;
        tx.commit()?;
        Ok(())
    }

    /// Downgrade another Web account's access proof without deleting local text or notes.
    pub fn invalidate_content_ownership(&self, account_key: Option<&str>) -> Result<()> {
        let owner = account_key.filter(|owner| !owner.is_empty());
        let tx = self.connection.unchecked_transaction()?;
        let changed = tx.execute(
            "UPDATE chapters SET content_status = 'unknown'
             WHERE book_id IN (SELECT id FROM books WHERE source = 'weread')
               AND content_status <> 'unknown'
               AND (?1 IS NULL OR content_account_key <> ?1)",
            [owner],
        )?;
        if changed > 0 {
            tx.execute(
                "UPDATE books SET cached_chapters = (
                    SELECT COUNT(*) FROM chapters c
                    WHERE c.book_id = books.id
                      AND c.content_status = 'full'
                      AND length(trim(COALESCE(c.body, ''))) > 0
                 ) WHERE source = 'weread'",
                [],
            )?;
        }
        tx.execute(
            "UPDATE download_tasks SET status = 'paused' WHERE status = 'complete'",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Clear cached chapter bodies from SQLite and reset `books.cached_chapters` to 0.
    pub fn clear_cached_bodies(&self) -> Result<()> {
        let tx = self.connection.unchecked_transaction()?;
        tx.execute(
            "UPDATE chapters SET body = NULL, content_status = 'unknown', content_account_key = ''
             WHERE body IS NOT NULL",
            [],
        )?;
        tx.execute("UPDATE books SET cached_chapters = 0", [])?;
        tx.commit()?;
        Ok(())
    }

    pub fn save_position(&self, position: &ReadingPosition) -> Result<()> {
        validate_identifier(&position.book_id)?;
        self.connection.execute(
            "INSERT INTO positions (book_id, chapter_index, char_offset, updated_at, device)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(book_id) DO UPDATE SET
               chapter_index = excluded.chapter_index,
               char_offset = excluded.char_offset,
               updated_at = excluded.updated_at,
               device = excluded.device",
            params![
                position.book_id,
                position.chapter_index,
                position.char_offset,
                position.updated_at,
                position.device
            ],
        )?;
        Ok(())
    }

    /// Persist both reading position and book progress in a single SQLite transaction.
    pub fn save_position_and_progress(
        &self,
        position: &ReadingPosition,
        progress: f32,
        finished: bool,
    ) -> Result<()> {
        validate_identifier(&position.book_id)?;
        validate_progress(progress)?;
        let tx = self.connection.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO positions (book_id, chapter_index, char_offset, updated_at, device)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(book_id) DO UPDATE SET
               chapter_index = excluded.chapter_index,
               char_offset = excluded.char_offset,
               updated_at = excluded.updated_at,
               device = excluded.device",
            params![
                position.book_id,
                position.chapter_index,
                position.char_offset,
                position.updated_at,
                position.device
            ],
        )?;
        ensure!(
            tx.execute(
                "UPDATE books SET progress = ?2, finished = ?3 WHERE id = ?1",
                params![position.book_id, progress, finished],
            )? > 0,
            "book does not exist"
        );
        tx.commit()?;
        Ok(())
    }

    pub fn position(&self, book_id: &str) -> Result<Option<ReadingPosition>> {
        Ok(self
            .connection
            .query_row(
                "SELECT book_id, chapter_index, char_offset, updated_at, device
                 FROM positions WHERE book_id = ?1",
                [book_id],
                |row| {
                    Ok(ReadingPosition {
                        book_id: row.get(0)?,
                        chapter_index: row.get(1)?,
                        char_offset: row.get(2)?,
                        updated_at: row.get(3)?,
                        device: row.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn save_annotation(&self, annotation: &Annotation) -> Result<()> {
        validate_identifier(&annotation.id)?;
        validate_identifier(&annotation.book_id)?;
        ensure!(
            annotation.end > annotation.start,
            "annotation range must be non-empty"
        );
        self.connection.execute(
            "INSERT INTO annotations (id, book_id, chapter_index, start_offset, end_offset, quote, note, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
               book_id = excluded.book_id,
               chapter_index = excluded.chapter_index,
               start_offset = excluded.start_offset,
               end_offset = excluded.end_offset,
               quote = excluded.quote,
               note = excluded.note,
               created_at = excluded.created_at",
            params![
                annotation.id,
                annotation.book_id,
                annotation.chapter_index,
                annotation.start,
                annotation.end,
                annotation.quote,
                annotation.note,
                annotation.created_at
            ],
        )?;
        Ok(())
    }

    /// Return up to `max_rows` annotations for a single book in one bounded query.
    pub fn list_book_annotations(&self, book_id: &str, max_rows: usize) -> Result<Vec<Annotation>> {
        if max_rows == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.connection.prepare(
            "SELECT id, book_id, chapter_index, start_offset, end_offset, quote, note, created_at
             FROM annotations
             WHERE book_id = ?1
             ORDER BY chapter_index ASC, start_offset ASC, created_at ASC, rowid ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![book_id, max_rows.min(10_000) as i64], read_annotation)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn list_all_annotations(&self, max_rows: usize) -> Result<Vec<Annotation>> {
        if max_rows == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.connection.prepare(
            "SELECT id, book_id, chapter_index, start_offset, end_offset, quote, note, created_at
             FROM annotations
             WHERE book_id NOT LIKE 'article:%'
             ORDER BY created_at DESC, rowid DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map([max_rows.min(10_000) as i64], read_annotation)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn save_bookmark(&self, bookmark: &Bookmark) -> Result<()> {
        validate_identifier(&bookmark.id)?;
        validate_identifier(&bookmark.book_id)?;
        self.connection.execute(
            "INSERT INTO bookmarks (id, book_id, chapter_index, char_offset, label, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
               book_id = excluded.book_id,
               chapter_index = excluded.chapter_index,
               char_offset = excluded.char_offset,
               label = excluded.label,
               created_at = excluded.created_at",
            params![
                bookmark.id,
                bookmark.book_id,
                bookmark.chapter_index,
                bookmark.char_offset,
                bookmark.label,
                bookmark.created_at
            ],
        )?;
        Ok(())
    }

    pub fn delete_bookmark(&self, id: &str) -> Result<bool> {
        let deleted = self
            .connection
            .execute("DELETE FROM bookmarks WHERE id = ?1", [id])?;
        Ok(deleted > 0)
    }

    /// Return up to `max_rows` bookmarks for a single book in one bounded query.
    pub fn list_book_bookmarks(&self, book_id: &str, max_rows: usize) -> Result<Vec<Bookmark>> {
        if max_rows == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.connection.prepare(
            "SELECT id, book_id, chapter_index, char_offset, label, created_at
             FROM bookmarks
             WHERE book_id = ?1
             ORDER BY chapter_index ASC, char_offset ASC, rowid ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![book_id, max_rows.min(10_000) as i64], read_bookmark)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn list_all_bookmarks(&self, max_rows: usize) -> Result<Vec<Bookmark>> {
        if max_rows == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.connection.prepare(
            "SELECT id, book_id, chapter_index, char_offset, label, created_at
             FROM bookmarks
             WHERE book_id NOT LIKE 'article:%'
             ORDER BY created_at DESC, rowid DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map([max_rows.min(10_000) as i64], read_bookmark)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn set_setting<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        validate_identifier(key)?;
        let encoded = serde_json::to_string(value).context("serialize setting")?;
        ensure!(
            encoded.len() <= MAX_SETTING_BYTES,
            "setting payload exceeds size limit"
        );
        self.connection.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, encoded],
        )?;
        Ok(())
    }

    pub fn setting<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let raw: Option<String> = self
            .connection
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?;
        match raw {
            Some(text) => {
                ensure!(
                    text.len() <= MAX_SETTING_BYTES,
                    "stored setting exceeds size limit"
                );
                Ok(Some(
                    serde_json::from_str(&text).context("deserialize setting")?,
                ))
            }
            None => Ok(None),
        }
    }

    #[cfg(test)]
    pub fn with_bounded_setting_text<T>(
        &self,
        key: &str,
        limits: StoredSettingReadLimits,
        read: impl FnOnce(&str, StoredSettingTextMetadata) -> Result<T>,
    ) -> Result<Option<T>> {
        let raw: Option<String> = self
            .connection
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?;
        match raw {
            Some(text) => {
                ensure!(
                    text.len() <= limits.max_bytes,
                    "stored setting exceeds bounded read limit"
                );
                let meta = StoredSettingTextMetadata {
                    encoded_bytes: text.len(),
                    utf8_bytes_upper: text.len(),
                };
                Ok(Some(read(&text, meta)?))
            }
            None => Ok(None),
        }
    }

    pub fn record_session(&self, session: &ReadingSession) -> Result<()> {
        validate_identifier(&session.id)?;
        ensure!(
            session.ended_at >= session.started_at,
            "reading session ends before it starts"
        );
        let elapsed = session
            .ended_at
            .checked_sub(session.started_at)
            .context("reading session range is too large")?;
        ensure!(
            session.seconds <= elapsed as u64,
            "active duration exceeds elapsed session time"
        );
        ensure!(
            session.seconds <= i64::MAX as u64,
            "reading duration is too large"
        );
        self.connection.execute(
            "INSERT INTO reading_sessions (id, book_id, started_at, ended_at, seconds)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
               book_id = excluded.book_id,
               started_at = excluded.started_at,
               ended_at = excluded.ended_at,
               seconds = excluded.seconds",
            params![
                session.id,
                session.book_id,
                session.started_at,
                session.ended_at,
                session.seconds as i64
            ],
        )?;
        Ok(())
    }

    /// Sessions overlapping the half-open interval `[from, until)`.
    pub fn sessions(&self, from: i64, until: i64) -> Result<Vec<ReadingSession>> {
        ensure!(from <= until, "invalid reading session range");
        if from == until {
            return Ok(Vec::new());
        }
        let mut stmt = self.connection.prepare(
            "SELECT id, book_id, started_at, ended_at, seconds
             FROM reading_sessions
             WHERE started_at < ?2 AND ended_at > ?1
             ORDER BY started_at",
        )?;
        let rows = stmt.query_map(params![from, until], |row| {
            Ok(ReadingSession {
                id: row.get(0)?,
                book_id: row.get(1)?,
                started_at: row.get(2)?,
                ended_at: row.get(3)?,
                seconds: row.get::<_, i64>(4)? as u64,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn remember_query(&self, query: &str) -> Result<()> {
        let query: String = query.trim().chars().take(256).collect();
        if query.is_empty() {
            return Ok(());
        }
        let tx = self.connection.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO query_history (query, sequence)
             VALUES (?1, (SELECT COALESCE(MAX(sequence), 0) + 1 FROM query_history))
             ON CONFLICT(query) DO UPDATE SET sequence = excluded.sequence",
            [&query],
        )?;
        tx.execute(
            "DELETE FROM query_history
             WHERE query NOT IN (SELECT query FROM query_history ORDER BY sequence DESC LIMIT ?1)",
            [MAX_RECENT_QUERIES as i64],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn recent_queries(&self, limit: usize) -> Result<Vec<String>> {
        let mut stmt = self
            .connection
            .prepare("SELECT query FROM query_history ORDER BY sequence DESC LIMIT ?1")?;
        let rows = stmt.query_map([limit.min(MAX_RECENT_QUERIES) as i64], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn clear_recent_queries(&self) -> Result<()> {
        self.connection.execute("DELETE FROM query_history", [])?;
        Ok(())
    }

    pub fn summary(&self) -> Result<StorageSummary> {
        let tx = self.connection.unchecked_transaction()?;
        let books: i64 = tx.query_row("SELECT COUNT(*) FROM books", [], |row| row.get(0))?;
        let (cached_chapters, body_bytes): (i64, i64) = tx.query_row(
            "SELECT
                COALESCE(SUM(CASE WHEN content_status = 'full' AND length(trim(COALESCE(body, ''))) > 0 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN body IS NOT NULL THEN octet_length(body) ELSE 0 END), 0)
             FROM chapters",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let annotations: i64 =
            tx.query_row("SELECT COUNT(*) FROM annotations", [], |row| row.get(0))?;
        let pending_tasks: i64 = tx.query_row(
            "SELECT COUNT(*) FROM download_tasks WHERE status IN ('pending','running','paused')",
            [],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(StorageSummary {
            books: books.max(0) as u64,
            cached_chapters: cached_chapters.max(0) as u64,
            body_bytes: body_bytes.max(0) as u64,
            annotations: annotations.max(0) as u64,
            pending_tasks: pending_tasks.max(0) as u64,
        })
    }
}

fn validate_identifier(id: &str) -> Result<()> {
    ensure!(!id.trim().is_empty(), "identifier cannot be empty");
    ensure!(id.len() <= 1024, "identifier exceeds length limit");
    Ok(())
}

fn validate_progress(progress: f32) -> Result<()> {
    ensure!(
        progress.is_finite() && (0.0..=1.0).contains(&progress),
        "progress must be between 0.0 and 1.0"
    );
    Ok(())
}

fn upsert_book_on(tx: &Connection, book: &Book) -> Result<()> {
    let cached_chapters: u32 = tx.query_row(
        "SELECT COUNT(*) FROM chapters
         WHERE book_id = ?1
           AND content_status = 'full'
           AND length(trim(COALESCE(body, ''))) > 0",
        [book.id.as_str()],
        |row| row.get(0),
    )?;
    tx.execute(
        "INSERT INTO books (
            id, title, author, category, intro, cover_url, source,
            progress, total_chapters, cached_chapters, updated, finished, on_shelf
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(id) DO UPDATE SET
            title = excluded.title,
            author = excluded.author,
            category = excluded.category,
            intro = CASE WHEN excluded.intro <> '' THEN excluded.intro ELSE books.intro END,
            cover_url = CASE WHEN excluded.cover_url <> '' THEN excluded.cover_url ELSE books.cover_url END,
            source = excluded.source,
            progress = excluded.progress,
            total_chapters = CASE WHEN excluded.total_chapters > 0 THEN excluded.total_chapters ELSE books.total_chapters END,
            cached_chapters = excluded.cached_chapters,
            updated = excluded.updated,
            finished = excluded.finished,
            on_shelf = excluded.on_shelf",
        params![
            book.id,
            book.title,
            book.author,
            book.category,
            book.intro,
            book.cover_url,
            book.source,
            book.progress,
            book.total_chapters,
            cached_chapters,
            book.updated,
            book.finished,
            book.on_shelf
        ],
    )?;
    Ok(())
}

fn refresh_book_chapter_counts_on(tx: &Connection, book_id: &str) -> Result<()> {
    tx.execute(
        "UPDATE books SET
            total_chapters = CASE
                WHEN (SELECT COUNT(*) FROM chapters WHERE book_id = ?1) > 0
                THEN (SELECT COUNT(*) FROM chapters WHERE book_id = ?1)
                ELSE total_chapters
            END,
            cached_chapters = (
                SELECT COUNT(*) FROM chapters
                WHERE book_id = ?1
                  AND content_status = 'full'
                  AND length(trim(COALESCE(body, ''))) > 0
            )
         WHERE id = ?1",
        [book_id],
    )?;
    Ok(())
}

fn remap_chapter_indices_on(
    tx: &Connection,
    book_id: &str,
    remap: &HashMap<u32, u32>,
) -> Result<()> {
    if let Some(old_pos_idx) = tx
        .query_row(
            "SELECT chapter_index FROM positions WHERE book_id = ?1",
            [book_id],
            |row| row.get::<_, u32>(0),
        )
        .optional()?
        && let Some(&new_idx) = remap.get(&old_pos_idx)
        && new_idx != ORPHANED_CHAPTER_INDEX
    {
        tx.execute(
            "UPDATE positions SET chapter_index = ?2 WHERE book_id = ?1",
            params![book_id, new_idx],
        )?;
    }

    for table in ["annotations", "bookmarks"] {
        let rows: Vec<(String, u32)> = {
            let mut stmt =
                tx.prepare(&format!("SELECT id, chapter_index FROM {table} WHERE book_id = ?1"))?;
            let iter = stmt.query_map([book_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
            iter.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let sql = format!("UPDATE {table} SET chapter_index = ?2 WHERE id = ?1");
        for (row_id, old_idx) in rows {
            if let Some(&new_idx) = remap.get(&old_idx) {
                tx.execute(&sql, params![row_id, new_idx])?;
            }
        }
    }
    Ok(())
}

fn read_book(row: &Row<'_>) -> rusqlite::Result<Book> {
    Ok(Book {
        id: row.get("id")?,
        title: row.get("title")?,
        author: row.get("author")?,
        category: row.get("category")?,
        intro: row.get("intro")?,
        cover_url: row.get("cover_url")?,
        source: row.get("source")?,
        progress: row.get("progress")?,
        total_chapters: row.get("total_chapters")?,
        cached_chapters: row.get("cached_chapters")?,
        updated: row.get("updated")?,
        finished: row.get("finished")?,
        on_shelf: row.get("on_shelf")?,
    })
}

fn read_book_metadata(row: &Row<'_>) -> rusqlite::Result<BookMetadata> {
    Ok(BookMetadata {
        id: row.get("id")?,
        title: row.get("title")?,
        author: row.get("author")?,
        category: row.get("category")?,
        cover_url: row.get("cover_url")?,
        source: row.get("source")?,
        progress: row.get("progress")?,
        total_chapters: row.get("total_chapters")?,
        cached_chapters: row.get("cached_chapters")?,
        updated: row.get("updated")?,
        finished: row.get("finished")?,
        on_shelf: row.get("on_shelf")?,
    })
}

fn read_chapter(row: &Row<'_>) -> rusqlite::Result<Chapter> {
    let body: Option<String> = row.get("body")?;
    let status: String = row.get("content_status")?;
    let content_status = ContentStatus::parse(&status).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid content status",
            )),
        )
    })?;
    Ok(Chapter {
        id: row.get("source_id")?,
        book_id: row.get("book_id")?,
        index: row.get("chapter_index")?,
        title: row.get("title")?,
        cached: content_status == ContentStatus::Full
            && body.as_deref().is_some_and(|b| !b.trim().is_empty()),
        body,
        content_status,
        content_account_key: row.get("content_account_key")?,
    })
}

fn read_annotation(row: &Row<'_>) -> rusqlite::Result<Annotation> {
    Ok(Annotation {
        id: row.get(0)?,
        book_id: row.get(1)?,
        chapter_index: row.get(2)?,
        start: row.get(3)?,
        end: row.get(4)?,
        quote: row.get(5)?,
        note: row.get(6)?,
        created_at: row.get(7)?,
    })
}

fn read_bookmark(row: &Row<'_>) -> rusqlite::Result<Bookmark> {
    Ok(Bookmark {
        id: row.get(0)?,
        book_id: row.get(1)?,
        chapter_index: row.get(2)?,
        char_offset: row.get(3)?,
        label: row.get(4)?,
        created_at: row.get(5)?,
    })
}

fn initialize_schema(connection: &mut Connection) -> Result<()> {
    let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        version == 0,
        "versioned development databases are unsupported; use a new data directory"
    );
    const EXPECTED_SCHEMA_OBJECTS: i64 = 14;
    let present: i64 = connection.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE
         (type = 'table' AND name IN (
             'books','chapters','positions','annotations','bookmarks',
             'download_tasks','settings','reading_sessions','query_history'
         )) OR (type = 'index' AND name IN (
             'annotations_metadata','annotations_created_at','bookmarks_book',
             'tasks_status','sessions_date'
         ))",
        [],
        |row| row.get(0),
    )?;
    if present == EXPECTED_SCHEMA_OBJECTS {
        return Ok(());
    }
    let tx = connection.transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS books (
            id TEXT PRIMARY KEY NOT NULL CHECK(length(id) > 0),
            title TEXT NOT NULL, author TEXT NOT NULL, category TEXT NOT NULL,
            intro TEXT NOT NULL, cover_url TEXT NOT NULL, source TEXT NOT NULL,
            progress REAL NOT NULL DEFAULT 0 CHECK(progress >= 0 AND progress <= 1),
            total_chapters INTEGER NOT NULL DEFAULT 0,
            cached_chapters INTEGER NOT NULL DEFAULT 0,
            updated INTEGER NOT NULL DEFAULT 0, finished INTEGER NOT NULL DEFAULT 0,
            on_shelf INTEGER NOT NULL DEFAULT 1
        );
        CREATE TABLE IF NOT EXISTS chapters (
            book_id TEXT NOT NULL REFERENCES books(id) ON DELETE CASCADE,
            chapter_index INTEGER NOT NULL CHECK(chapter_index >= 0),
            source_id TEXT NOT NULL, title TEXT NOT NULL, body TEXT,
            content_status TEXT NOT NULL DEFAULT 'unknown'
                CHECK(content_status IN ('unknown','full','preview','locked')),
            content_account_key TEXT NOT NULL DEFAULT '',
            PRIMARY KEY(book_id, chapter_index)
        );
        CREATE TABLE IF NOT EXISTS positions (
            book_id TEXT PRIMARY KEY NOT NULL REFERENCES books(id) ON DELETE CASCADE,
            chapter_index INTEGER NOT NULL, char_offset INTEGER NOT NULL,
            updated_at INTEGER NOT NULL, device TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS annotations (
            id TEXT PRIMARY KEY NOT NULL,
            book_id TEXT NOT NULL REFERENCES books(id) ON DELETE CASCADE,
            chapter_index INTEGER NOT NULL, start_offset INTEGER NOT NULL,
            end_offset INTEGER NOT NULL CHECK(end_offset > start_offset),
            quote TEXT NOT NULL, note TEXT NOT NULL, created_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS annotations_metadata ON annotations(book_id,chapter_index,start_offset,created_at);
        CREATE INDEX IF NOT EXISTS annotations_created_at ON annotations(created_at);
        CREATE TABLE IF NOT EXISTS bookmarks (
            id TEXT PRIMARY KEY NOT NULL,
            book_id TEXT NOT NULL REFERENCES books(id) ON DELETE CASCADE,
            chapter_index INTEGER NOT NULL, char_offset INTEGER NOT NULL,
            label TEXT NOT NULL, created_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS bookmarks_book ON bookmarks(book_id,chapter_index,char_offset);
        CREATE TABLE IF NOT EXISTS download_tasks (
            id TEXT PRIMARY KEY NOT NULL,
            book_id TEXT NOT NULL REFERENCES books(id) ON DELETE CASCADE,
            status TEXT NOT NULL CHECK(status IN ('pending','running','paused','complete','cancelled','failed')),
            updated_at INTEGER NOT NULL, payload TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS tasks_status ON download_tasks(status,updated_at);
        CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY NOT NULL,value TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS reading_sessions (
            id TEXT PRIMARY KEY NOT NULL,
            book_id TEXT NOT NULL REFERENCES books(id) ON DELETE CASCADE,
            started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL,
            seconds INTEGER NOT NULL CHECK(seconds >= 0 AND ended_at >= started_at)
        );
        CREATE INDEX IF NOT EXISTS sessions_date ON reading_sessions(started_at);
        CREATE TABLE IF NOT EXISTS query_history (query TEXT PRIMARY KEY NOT NULL,sequence INTEGER NOT NULL);",
    )?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_zero_user_version_without_modifying_database() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("versioned.sqlite");
        let conn = Connection::open(&path)?;
        conn.execute_batch(
            "CREATE TABLE retained (value TEXT NOT NULL);
             INSERT INTO retained VALUES ('keep');
             PRAGMA user_version = 3;",
        )?;
        drop(conn);

        let err = Store::open(&path).err().context("expected version error")?;
        assert!(err.to_string().contains("use a new data directory"));
        let conn = Connection::open(&path)?;
        let val: String = conn.query_row("SELECT value FROM retained", [], |r| r.get(0))?;
        assert_eq!(val, "keep");
        Ok(())
    }

    #[test]
    fn roundtrips_books_catalog_reordering_positions_marks_sessions_and_summary() -> Result<()> {
        let store = Store::open(":memory:")?;
        let mut book = Book::new("b1", "Three-Body");
        book.author = "Liu Cixin".to_owned();
        book.category = "Sci-Fi".to_owned();
        book.source = "local".to_owned();
        store.upsert_book(&book)?;
        assert!(store.book_exists("b1")?);
        assert_eq!(store.book_on_shelf("b1")?, Some(true));

        let ch0 = Chapter {
            id: "uid-0".to_owned(),
            book_id: "b1".to_owned(),
            index: 0,
            title: "Ch 0".to_owned(),
            cached: true,
            body: Some("Body zero".to_owned()),
            content_status: ContentStatus::Full,
            content_account_key: String::new(),
        };
        let ch1 = Chapter {
            id: "uid-1".to_owned(),
            book_id: "b1".to_owned(),
            index: 1,
            title: "Ch 1".to_owned(),
            cached: false,
            body: None,
            content_status: ContentStatus::Unknown,
            content_account_key: String::new(),
        };
        store.replace_catalog("b1", &[ch0, ch1])?;
        assert_eq!(store.chapter_body("b1", 0)?.as_deref(), Some("Body zero"));
        assert_eq!(store.chapter_uid("b1", 1)?.as_deref(), Some("uid-1"));

        let pos = ReadingPosition {
            book_id: "b1".to_owned(),
            chapter_index: 0,
            char_offset: 12,
            updated_at: 100,
            device: "scribe".to_owned(),
        };
        store.save_position_and_progress(&pos, 0.5, false)?;
        assert_eq!(store.position("b1")?, Some(pos));

        store.save_annotation(&Annotation {
            id: "a1".to_owned(),
            book_id: "b1".to_owned(),
            chapter_index: 0,
            start: 0,
            end: 5,
            quote: "Body ".to_owned(),
            note: "Great".to_owned(),
            created_at: 10,
        })?;
        store.save_bookmark(&Bookmark {
            id: "bm1".to_owned(),
            book_id: "b1".to_owned(),
            chapter_index: 0,
            char_offset: 4,
            label: "Mark".to_owned(),
            created_at: 20,
        })?;

        // Reorder catalog: uid-0 moves from index 0 -> 1; cached body & marks follow it!
        let reordered = [
            Chapter {
                id: "uid-1".to_owned(),
                book_id: "b1".to_owned(),
                index: 0,
                title: "Ch 1".to_owned(),
                ..Chapter::default()
            },
            Chapter {
                id: "uid-0".to_owned(),
                book_id: "b1".to_owned(),
                index: 1,
                title: "Ch 0".to_owned(),
                ..Chapter::default()
            },
        ];
        store.replace_catalog("b1", &reordered)?;
        assert_eq!(store.chapter_body("b1", 1)?.as_deref(), Some("Body zero"));
        assert_eq!(store.position("b1")?.unwrap().chapter_index, 1);
        assert_eq!(store.list_book_annotations("b1", 10)?[0].chapter_index, 1);
        assert_eq!(store.list_book_bookmarks("b1", 10)?[0].chapter_index, 1);

        // Search, sessions, queries, settings, summary.
        assert_eq!(store.search_book_metadata("sci-fi", true)?.len(), 1);
        store.set_on_shelf("b1", false)?;
        assert!(store.search_book_metadata("sci-fi", true)?.is_empty());

        store.record_session(&ReadingSession {
            id: "s1".to_owned(),
            book_id: "b1".to_owned(),
            started_at: 1000,
            ended_at: 1600,
            seconds: 400,
        })?;
        assert_eq!(store.sessions(0, 2000)?.len(), 1);

        store.remember_query("three")?;
        store.remember_query("body")?;
        assert_eq!(store.recent_queries(5)?, vec!["body", "three"]);

        store.set_setting("k", &42u32)?;
        assert_eq!(store.setting::<u32>("k")?, Some(42));

        let sum = store.summary()?;
        assert_eq!(sum.books, 1);
        assert_eq!(sum.cached_chapters, 1);
        assert_eq!(sum.annotations, 1);
        assert!(store.delete_bookmark("bm1")?);
        assert!(store.list_book_bookmarks("b1", 10)?.is_empty());
        Ok(())
    }
}

use anyhow::Result;
use chrono::{Duration, Utc};

use crate::{
    domain::{Book, Chapter, ReadingPosition, ReadingSession},
    i18n,
    store::Store,
};

/// Explicit interface fixtures. These records never enter a real account store.
pub fn seed(store: &Store) -> Result<()> {
    if store.setting::<bool>("demo.seeded")?.unwrap_or(false) {
        return seed_feeds(store);
    }
    let rows: Vec<DemoBook> =
        serde_json::from_slice(kindle_fonts::cold_deferred_bytes!("../assets/demo/catalog.json"))?;
    let demo_books: Vec<Book> = rows
        .into_iter()
        .enumerate()
        .map(|(index, row)| Book {
            id: format!("demo-{index}"),
            title: row.title,
            author: row.author,
            category: i18n::text("sample_category"),
            intro: i18n::text("sample_intro"),
            source: "demo".into(),
            progress: if index == 0 { 0.22 } else { 0.0 },
            total_chapters: if index == 0 { 3 } else { 0 },
            updated: index == 1 || index == 4,
            on_shelf: true,
            ..Default::default()
        })
        .collect();
    store.upsert_books(&demo_books)?;
    let chapters: Vec<DemoChapter> =
        serde_json::from_slice(kindle_fonts::cold_deferred_bytes!("../assets/demo/chapters.json"))?;
    let demo_chapters: Vec<Chapter> = chapters
        .into_iter()
        .enumerate()
        .map(|(index, chapter)| Chapter {
            id: format!("demo-chapter-{index}"),
            book_id: "demo-0".into(),
            index: index as u32,
            title: chapter.title,
            cached: true,
            body: Some(chapter.body),
            content_status: crate::domain::ContentStatus::Full,
            ..Chapter::default()
        })
        .collect();
    store.upsert_chapters(&demo_chapters)?;
    store.save_position(&ReadingPosition {
        book_id: "demo-0".into(),
        device: "demo".into(),
        ..Default::default()
    })?;
    for day in 0..7_i64 {
        let started_at = (Utc::now() - Duration::days(day) - Duration::hours(3)).timestamp();
        let seconds = (18 + day * 7) as u64 * 60;
        store.record_session(&ReadingSession {
            id: format!("demo-session-{day}"),
            book_id: "demo-0".into(),
            started_at,
            ended_at: started_at + seconds as i64,
            seconds,
        })?;
    }
    store.set_setting("demo.seeded", &true)?;
    seed_feeds(store)
}

fn seed_feeds(store: &Store) -> Result<()> {
    if store.setting::<bool>("demo.feeds-seeded")?.unwrap_or(false) {
        return Ok(());
    }
    let account = crate::source::MpAccount {
        id: "demo-publication".into(),
        name: i18n::text("demo_publication"),
        updated_at: Utc::now().timestamp(),
        ..Default::default()
    };
    let mut articles = Vec::new();
    let mut feed_books = Vec::new();
    let mut feed_chapters = Vec::new();
    for (index, chapter) in store.chapters("demo-0")?.into_iter().enumerate() {
        let id = format!("demo-article-{index}");
        let body = chapter.body.unwrap_or_default();
        articles.push(crate::source::MpArticle {
            id: id.clone(),
            account_id: account.id.clone(),
            title: chapter.title.clone(),
            author: i18n::text(match index {
                0 => "sample_chapter_author",
                1 => "sample_lanting_author",
                _ => "sample_loushi_author",
            }),
            published_at: (Utc::now() - Duration::days(index as i64)).timestamp(),
            ..Default::default()
        });
        feed_books.push(Book {
            id: format!("article:{id}"),
            title: chapter.title.clone(),
            source: "demo-article".into(),
            total_chapters: 1,
            ..Default::default()
        });
        feed_chapters.push(Chapter {
            id: format!("article:{id}:0"),
            book_id: format!("article:{id}"),
            index: 0,
            title: chapter.title,
            cached: true,
            body: Some(body.clone()),
            content_status: crate::domain::ContentStatus::Full,
            ..Chapter::default()
        });
        let html = body
            .split('\n')
            .map(|paragraph| format!("<p>{paragraph}</p>"))
            .collect::<String>();
        store.set_setting(&format!("article.html:{id}"), &html)?;
    }
    store.upsert_books(&feed_books)?;
    store.upsert_chapters(&feed_chapters)?;
    let mut publications = std::collections::BTreeMap::new();
    publications.insert(account.id.clone(), articles);
    store.set_setting("mp.accounts", &vec![account])?;
    store.set_setting("mp.articles", &publications)?;
    store.set_setting("demo.feeds-seeded", &true)
}

#[derive(serde::Deserialize)]
struct DemoBook {
    title: String,
    author: String,
}
#[derive(serde::Deserialize)]
struct DemoChapter {
    title: String,
    body: String,
}

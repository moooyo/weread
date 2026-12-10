//! Offline import of UTF-8 TXT and unencrypted EPUB files, delegating chapter
//! indexing and EPUB OPF/NCX parsing to `kindle-local-import`.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use kindle_hw::archive_guard::{ArchiveBudget, ArchiveBudgetTracker, validate_archive_member_name};
use kindle_local_import::{
    EpubReadingDirection, TxtChapterSpan, decode_txt_bytes, index_txt_chapters,
    parse_epub_container_opf_path, parse_epub_ncx_toc, parse_epub_opf_spine,
};
use scraper::{ElementRef, Html, node::Node};
use sha2::{Digest, Sha256};
use zip::ZipArchive;

use crate::domain::{Book, Chapter, ContentStatus};

const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_BOOK_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ENTRY_BYTES: u64 = 8 * 1024 * 1024;
const MAX_ENTRIES: usize = 8192;
const TEXT_CHAPTER_BYTES: usize = 128 * 1024;

#[derive(Debug)]
pub struct ImportedBook {
    pub book: Book,
    pub chapters: Vec<Chapter>,
    pub cover_path: Option<String>,
    pub reading_direction: EpubReadingDirection,
}

/// Zero-copy chapter span indexing backed directly by `kindle-local-import`.
pub fn index_local_txt_spans(text: &str) -> Vec<TxtChapterSpan> {
    index_txt_chapters(text)
}

/// Import a local `.txt` or `.epub` file completely offline.
pub fn import_file(path: &Path) -> Result<ImportedBook> {
    let file = File::open(path).context("open local import")?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "import path is not a regular file");
    ensure!(
        meta.len() <= MAX_FILE_BYTES,
        "import exceeds the 64 MiB file limit"
    );

    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_FILE_BYTES,
        "import exceeds the 64 MiB file limit"
    );

    let id = format!("local-{:x}", Sha256::digest(&bytes));
    let fallback_title = path
        .file_stem()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("Imported book");
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    match extension.as_str() {
        "txt" => import_text(&bytes, &id, fallback_title),
        "epub" => import_epub(&bytes, &id, fallback_title),
        _ => bail!("supported local import formats are UTF-8 TXT and unencrypted EPUB"),
    }
}

fn import_text(bytes: &[u8], id: &str, fallback_title: &str) -> Result<ImportedBook> {
    ensure!(
        bytes.len() as u64 <= MAX_BOOK_BYTES,
        "text exceeds the 32 MiB book limit"
    );
    let text = decode_txt_bytes(bytes).context("decode TXT import")?;
    ensure!(
        !text.contains('\0'),
        "TXT import contains binary null characters"
    );
    ensure!(!text.trim().is_empty(), "text has no readable content");

    let spans = index_txt_chapters(&text);
    let mut chapters = Vec::new();
    for span in spans {
        let body = span.body(&text).trim();
        if body.is_empty() {
            continue;
        }
        let title = if span.title.trim().is_empty() {
            fallback_title.to_owned()
        } else {
            span.title
        };
        append_chunked_chapters(id, &title, body, &mut chapters)?;
    }
    if chapters.is_empty() {
        append_chunked_chapters(id, fallback_title, text.trim(), &mut chapters)?;
    }

    Ok(build_imported_book(
        id,
        fallback_title,
        "",
        "",
        chapters,
        None,
        EpubReadingDirection::Default,
    ))
}

fn import_epub(bytes: &[u8], id: &str, fallback_title: &str) -> Result<ImportedBook> {
    let mut archive = ZipArchive::new_with_file_limit(Cursor::new(bytes), MAX_ENTRIES)
        .context("open EPUB archive")?;
    ensure!(
        archive.len() <= MAX_ENTRIES,
        "EPUB contains too many entries"
    );
    ensure!(
        archive.by_name("META-INF/encryption.xml").is_err(),
        "encrypted EPUB files are unsupported"
    );

    let mut tracker = ArchiveBudgetTracker::new(ArchiveBudget {
        max_entries: MAX_ENTRIES,
        max_entry_bytes: MAX_ENTRY_BYTES,
        max_total_bytes: MAX_BOOK_BYTES,
    });
    let container_xml = read_zip_text(&mut archive, "META-INF/container.xml", &mut tracker)?;
    let opf_path =
        parse_epub_container_opf_path(&container_xml).context("parse EPUB container.xml")?;
    let opf_xml = read_zip_text(&mut archive, &opf_path, &mut tracker)?;
    let spine = parse_epub_opf_spine(&opf_path, &opf_xml).context("parse EPUB OPF spine")?;

    // Optional NCX titles keyed by archive-relative path (without fragment).
    let ncx_titles = load_ncx_titles(&mut archive, &mut tracker);

    let book_title = spine
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_title);
    let author = spine.creator.as_deref().map(str::trim).unwrap_or_default();
    let intro = spine
        .description
        .as_deref()
        .map(str::trim)
        .unwrap_or_default();

    let mut seen_paths = HashSet::new();
    let mut chapters = Vec::new();
    for path in &spine.spine_paths {
        if !seen_paths.insert(path.as_str()) {
            continue;
        }
        let Ok(xhtml) = read_zip_text(&mut archive, path, &mut tracker) else {
            continue;
        };
        let (heading, body) = extract_xhtml_text(&xhtml);
        if body.is_empty() {
            continue;
        }
        let title = ncx_titles
            .get(path.as_str())
            .cloned()
            .or(heading)
            .unwrap_or_else(|| format!("Chapter {}", chapters.len() + 1));
        append_chunked_chapters(id, &title, &body, &mut chapters)?;
    }

    ensure!(
        !chapters.is_empty(),
        "EPUB spine contains no readable chapters"
    );

    Ok(build_imported_book(
        id,
        book_title,
        author,
        intro,
        chapters,
        spine.cover_path,
        spine.reading_direction,
    ))
}

fn read_zip_text(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    name: &str,
    tracker: &mut ArchiveBudgetTracker,
) -> Result<String> {
    validate_archive_member_name(name, 512)
        .map_err(|err| anyhow::anyhow!("invalid EPUB entry name {name:?}: {err}"))?;
    let entry = archive
        .by_name(name)
        .with_context(|| format!("missing or encrypted EPUB entry: {name}"))?;
    ensure!(!entry.is_dir(), "EPUB reading entry is a directory");
    tracker
        .admit_entry(entry.size())
        .map_err(|err| anyhow::anyhow!("EPUB archive budget exceeded on {name:?}: {err}"))?;
    let mut raw = Vec::new();
    entry
        .take(MAX_ENTRY_BYTES + 1)
        .read_to_end(&mut raw)
        .with_context(|| format!("read EPUB entry: {name}"))?;
    ensure!(
        raw.len() as u64 <= MAX_ENTRY_BYTES,
        "EPUB entry exceeds the 8 MiB limit"
    );
    tracker
        .record_read_bytes(raw.len() as u64)
        .map_err(|err| anyhow::anyhow!("EPUB archive budget exceeded on {name:?}: {err}"))?;
    let text = decode_txt_bytes(&raw).with_context(|| format!("decode EPUB text: {name}"))?;
    Ok(text)
}

fn load_ncx_titles(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    tracker: &mut ArchiveBudgetTracker,
) -> HashMap<String, String> {
    let mut ncx_path = None;
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            let name = entry.name();
            if name.to_ascii_lowercase().ends_with(".ncx") {
                ncx_path = Some(name.to_owned());
                break;
            }
        }
    }
    let Some(path) = ncx_path else {
        return HashMap::new();
    };
    let Ok(xml) = read_zip_text(archive, &path, tracker) else {
        return HashMap::new();
    };
    let Ok(entries) = parse_epub_ncx_toc(&path, &xml) else {
        return HashMap::new();
    };
    let mut titles = HashMap::with_capacity(entries.len());
    for entry in entries {
        let base = entry
            .href
            .split_once('#')
            .map_or(entry.href.as_str(), |(p, _)| p);
        let label = entry.label.trim();
        if !base.is_empty() && !label.is_empty() {
            titles
                .entry(base.to_owned())
                .or_insert_with(|| label.to_owned());
        }
    }
    titles
}

fn extract_xhtml_text(xhtml: &str) -> (Option<String>, String) {
    let doc = Html::parse_document(xhtml);
    let mut heading: Option<String> = None;
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current = String::new();

    enum Step<'a> {
        El(ElementRef<'a>),
        Text(&'a str),
        Flush,
    }

    let mut stack = vec![Step::El(doc.root_element())];
    while let Some(step) = stack.pop() {
        match step {
            Step::Text(t) => {
                for ch in t.chars() {
                    if ch.is_whitespace() || ch == '\u{00a0}' {
                        if !current.is_empty() && !current.ends_with(' ') {
                            current.push(' ');
                        }
                    } else if ch != '\u{200b}' && ch != '\u{feff}' {
                        current.push(ch);
                    }
                }
            }
            Step::Flush => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    paragraphs.push(trimmed.to_owned());
                }
                current.clear();
            }
            Step::El(el) => {
                let tag = el.value().name();
                if matches!(
                    tag,
                    "head" | "script" | "style" | "noscript" | "template" | "svg"
                ) {
                    continue;
                }
                if heading.is_none() && matches!(tag, "h1" | "h2" | "h3") {
                    let h: String = el.text().collect();
                    let h = h.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !h.is_empty() {
                        heading = Some(h);
                    }
                }
                if tag == "br" {
                    let trimmed = current.trim();
                    if !trimmed.is_empty() {
                        paragraphs.push(trimmed.to_owned());
                    }
                    current.clear();
                    continue;
                }
                let is_block = matches!(
                    tag,
                    "p" | "div"
                        | "section"
                        | "article"
                        | "blockquote"
                        | "li"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                        | "tr"
                        | "pre"
                );
                if is_block {
                    let trimmed = current.trim();
                    if !trimmed.is_empty() {
                        paragraphs.push(trimmed.to_owned());
                    }
                    current.clear();
                    stack.push(Step::Flush);
                }
                for child in el.children().rev() {
                    match child.value() {
                        Node::Text(t) => stack.push(Step::Text(t)),
                        Node::Element(_) => {
                            if let Some(child_el) = ElementRef::wrap(child) {
                                stack.push(Step::El(child_el));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        paragraphs.push(trimmed.to_owned());
    }
    (heading, paragraphs.join("\n"))
}

fn append_chunked_chapters(
    book_id: &str,
    base_title: &str,
    mut rest: &str,
    chapters: &mut Vec<Chapter>,
) -> Result<()> {
    let mut part_no = 0usize;
    while !rest.is_empty() {
        ensure!(chapters.len() < MAX_ENTRIES, "import contains too many chapters");
        let mut end = rest.len().min(TEXT_CHAPTER_BYTES);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        if end < rest.len()
            && let Some(nl) = rest[..end].rfind('\n').filter(|idx| *idx >= end / 2)
        {
            end = nl;
        }
        let body = rest[..end].trim();
        rest = rest[end..].trim_start();
        if body.is_empty() {
            continue;
        }
        part_no += 1;
        let title = if part_no == 1 && rest.is_empty() {
            base_title.to_owned()
        } else {
            format!("{base_title} ({part_no})")
        };
        let index = chapters.len() as u32;
        chapters.push(Chapter {
            id: format!("{book_id}:{index}"),
            book_id: book_id.to_owned(),
            index,
            title,
            cached: true,
            body: Some(body.to_owned()),
            content_status: ContentStatus::Full,
            content_account_key: String::new(),
        });
    }
    Ok(())
}

fn build_imported_book(
    id: &str,
    title: &str,
    author: &str,
    intro: &str,
    chapters: Vec<Chapter>,
    cover_path: Option<String>,
    reading_direction: EpubReadingDirection,
) -> ImportedBook {
    let count = chapters.len() as u32;
    let book = Book {
        id: id.to_owned(),
        title: title.to_owned(),
        author: author.to_owned(),
        category: String::new(),
        intro: intro.to_owned(),
        cover_url: String::new(),
        source: "local".to_owned(),
        progress: 0.0,
        total_chapters: count,
        cached_chapters: count,
        updated: false,
        finished: false,
        on_shelf: true,
    };
    ImportedBook {
        book,
        chapters,
        cover_path,
        reading_direction,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    #[test]
    fn imports_utf8_txt_with_chapter_headings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sample.txt");
        std::fs::write(&path, "第一章 启程\n第一段内容。\n\n第二章 远行\n第二段内容。\n")?;
        let imported = import_file(&path)?;
        assert_eq!(imported.book.source, "local");
        assert_eq!(imported.chapters.len(), 2);
        assert!(imported.chapters[0].title.contains("第一章"));
        assert!(imported.chapters[1].body.as_deref().unwrap().contains("第二段"));
        Ok(())
    }

    #[test]
    fn imports_unencrypted_epub_with_opf_and_ncx() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("demo.epub");
        let file = File::create(&path)?;
        let mut zip = zip::ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        zip.start_file("META-INF/container.xml", opts)?;
        zip.write_all(br#"<container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#)?;
        zip.start_file("OEBPS/content.opf", opts)?;
        zip.write_all(
            br#"<package>
              <metadata><dc:title>Demo EPUB</dc:title><dc:creator>Author</dc:creator></metadata>
              <manifest>
                <item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
                <item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
              </manifest>
              <spine><itemref idref="c1"/></spine>
            </package>"#,
        )?;
        zip.start_file("OEBPS/toc.ncx", opts)?;
        zip.write_all(br#"<ncx><navMap><navPoint id="n1"><navLabel><text>Opening</text></navLabel><content src="ch1.xhtml"/></navPoint></navMap></ncx>"#)?;
        zip.start_file("OEBPS/ch1.xhtml", opts)?;
        zip.write_all(b"<html><body><h1>Heading</h1><p>Hello EPUB.</p></body></html>")?;
        zip.finish()?;

        let imported = import_file(&path)?;
        assert_eq!(imported.book.title, "Demo EPUB");
        assert_eq!(imported.book.author, "Author");
        assert_eq!(imported.chapters.len(), 1);
        assert_eq!(imported.chapters[0].title, "Opening");
        assert!(imported.chapters[0].body.as_deref().unwrap().contains("Hello EPUB."));
        Ok(())
    }
}

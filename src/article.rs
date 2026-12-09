//! Compact HTML article and chapter extractor producing `ArticleDocument`
//! blocks (`Heading`, `Quote`, `Paragraph`, `Image`) for `kindle-text-layout`.

use std::collections::HashSet;

use scraper::{ElementRef, Html, node::Node};
use sha2::{Digest, Sha256};
use url::Url;

const MAX_HTML_IMAGES: usize = 256;
const MAX_HTML_NODES: usize = 65_536;
const MAX_IMAGE_URL_BYTES: usize = 4096;

#[derive(Debug, thiserror::Error)]
#[error("article HTML exceeds processing bounds")]
pub struct ArticleParseError;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArticleImage {
    pub id: String,
    pub url: String,
    pub caption: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TextKind {
    Heading,
    Quote,
    #[default]
    Paragraph,
}

#[derive(Clone, Debug)]
enum SourceBlock {
    Text { kind: TextKind, text: String },
    Image { image: ArticleImage },
}

#[derive(Clone, Debug, Default)]
pub struct ArticleDocument {
    blocks: Vec<SourceBlock>,
    /// Count of embedded video/audio/iframe elements omitted on e-ink.
    pub media_count: usize,
}

/// Fast upper-bound check before planning chapter image downloads.
pub(crate) fn check_anchor_preparation_work(document: &Html) -> Result<(), ArticleParseError> {
    if document.tree.nodes().count() > MAX_HTML_NODES {
        return Err(ArticleParseError);
    }
    Ok(())
}

impl ArticleDocument {
    /// Parse HTML into normalized text and inline-image blocks, falling back to
    /// `fallback_text` when the HTML yields no readable content.
    pub fn parse_checked(html: &str, fallback_text: &str) -> Result<Self, ArticleParseError> {
        let document = Html::parse_document(html);
        if document.tree.nodes().count() > MAX_HTML_NODES {
            return Err(ArticleParseError);
        }
        let container = find_content_container(&document).unwrap_or_else(|| document.root_element());
        let mut collector = Collector::default();
        collector.visit(container, TextKind::Paragraph)?;
        collector.flush();

        let mut blocks = collector.blocks;
        if blocks.is_empty() && !fallback_text.trim().is_empty() {
            for paragraph in fallback_text.split('\n') {
                let text = normalize_text(paragraph);
                if !text.is_empty() {
                    blocks.push(SourceBlock::Text {
                        kind: TextKind::Paragraph,
                        text,
                    });
                }
            }
        }
        Ok(Self {
            blocks,
            media_count: collector.media_count,
        })
    }

    pub fn images(&self) -> Vec<ArticleImage> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for block in &self.blocks {
            if let SourceBlock::Image { image } = block
                && seen.insert(image.id.as_str())
            {
                out.push(image.clone());
            }
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Project parsed blocks into `kindle_text_layout::RichBlock` items.
    pub fn to_rich_blocks(&self) -> Vec<kindle_text_layout::RichBlock> {
        use kindle_text_layout::{RichBlock, SpanStyle, StyledSpan};

        let mut out = Vec::with_capacity(self.blocks.len());
        for block in &self.blocks {
            match block {
                SourceBlock::Text {
                    kind: TextKind::Heading,
                    text,
                } if !text.trim().is_empty() => {
                    out.push(RichBlock::Heading {
                        level: 2,
                        text: text.clone(),
                    });
                }
                SourceBlock::Text {
                    kind: TextKind::Quote,
                    text,
                } if !text.trim().is_empty() => {
                    out.push(RichBlock::Paragraph {
                        text: text.clone(),
                        spans: vec![StyledSpan {
                            start: 0,
                            end: text.len(),
                            style: SpanStyle::Quote,
                            link_id: None,
                        }],
                        indent_em: 0.0,
                        quote_bar: true,
                    });
                }
                SourceBlock::Text {
                    kind: TextKind::Paragraph,
                    text,
                } if !text.trim().is_empty() => {
                    out.push(RichBlock::Paragraph {
                        text: text.clone(),
                        spans: Vec::new(),
                        indent_em: 2.0,
                        quote_bar: false,
                    });
                }
                SourceBlock::Image { image } => {
                    out.push(RichBlock::Image {
                        image_id: image.id.clone(),
                        width_px: 640,
                        height_px: 420,
                        caption: (!image.caption.is_empty()).then(|| image.caption.clone()),
                    });
                }
                SourceBlock::Text { .. } => {}
            }
        }
        out
    }

    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            if let SourceBlock::Text { text, .. } = block {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
        out
    }
}

fn find_content_container(document: &Html) -> Option<ElementRef<'_>> {
    for node in document.tree.nodes() {
        let Some(el) = ElementRef::wrap(node) else {
            continue;
        };
        if el.parent().is_none() {
            continue;
        }
        let val = el.value();
        if val.attr("id") == Some("js_content") {
            return Some(el);
        }
        if let Some(classes) = val.attr("class")
            && classes
                .split_whitespace()
                .any(|c| matches!(c, "rich_media_content" | "article-content" | "entry-content"))
        {
            return Some(el);
        }
    }
    None
}

fn is_suppressed_class(classes: &str) -> bool {
    classes.split_whitespace().any(|c| {
        matches!(
            c,
            "rich_media_title"
                | "rich_media_meta_list"
                | "qr_code_pc"
                | "reward_area"
                | "js_related_articles"
                | "weui-hidden"
        )
    })
}

fn is_suppressed_style(style: &str) -> bool {
    for decl in style.split(';') {
        let Some((k, v)) = decl.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if (key.eq_ignore_ascii_case("display") && val.eq_ignore_ascii_case("none"))
            || (key.eq_ignore_ascii_case("visibility") && val.eq_ignore_ascii_case("hidden"))
        {
            return true;
        }
    }
    false
}

#[derive(Default)]
struct Collector {
    blocks: Vec<SourceBlock>,
    pending: String,
    pending_kind: TextKind,
    media_count: usize,
    image_count: usize,
}

impl Collector {
    fn flush(&mut self) {
        let trimmed = self.pending.trim();
        if !trimmed.is_empty() {
            self.blocks.push(SourceBlock::Text {
                kind: self.pending_kind,
                text: trimmed.to_owned(),
            });
        }
        self.pending.clear();
    }

    fn append(&mut self, text: &str, kind: TextKind) {
        if kind != self.pending_kind {
            self.flush();
            self.pending_kind = kind;
        }
        push_normalized(&mut self.pending, text);
    }

    fn visit(&mut self, root: ElementRef<'_>, inherited: TextKind) -> Result<(), ArticleParseError> {
        enum Work<'n> {
            El(ElementRef<'n>, TextKind),
            Text(&'n str, TextKind),
            Flush,
        }
        let mut stack = vec![Work::El(root, inherited)];
        while let Some(work) = stack.pop() {
            match work {
                Work::Text(text, kind) => self.append(text, kind),
                Work::Flush => self.flush(),
                Work::El(el, inherited) => {
                    let node = el.value();
                    let tag = node.name();
                    if matches!(
                        tag,
                        "head" | "script" | "style" | "noscript" | "template" | "svg" | "canvas"
                    ) || node.attr("hidden").is_some()
                        || node.attr("aria-hidden") == Some("true")
                        || node.attr("id") == Some("activity-name")
                        || node.attr("class").is_some_and(is_suppressed_class)
                        || node.attr("style").is_some_and(is_suppressed_style)
                    {
                        continue;
                    }
                    if matches!(
                        tag,
                        "video" | "audio" | "iframe" | "object" | "embed" | "mp-video" | "mpvoice"
                    ) {
                        self.media_count += 1;
                        continue;
                    }
                    if tag == "img" {
                        self.flush();
                        self.add_image(el)?;
                        continue;
                    }
                    if tag == "figcaption" {
                        self.flush();
                        let raw: String = el.text().collect();
                        let caption = normalize_text(&raw);
                        if !caption.is_empty() {
                            if let Some(SourceBlock::Image { image }) = self.blocks.last_mut() {
                                image.caption = caption;
                            } else {
                                self.blocks.push(SourceBlock::Text {
                                    kind: inherited,
                                    text: caption,
                                });
                            }
                        }
                        continue;
                    }
                    if tag == "br" {
                        self.flush();
                        continue;
                    }
                    let is_block = matches!(
                        tag,
                        "address"
                            | "article"
                            | "aside"
                            | "blockquote"
                            | "dd"
                            | "details"
                            | "div"
                            | "dl"
                            | "dt"
                            | "fieldset"
                            | "figure"
                            | "footer"
                            | "form"
                            | "h1"
                            | "h2"
                            | "h3"
                            | "h4"
                            | "h5"
                            | "h6"
                            | "header"
                            | "hr"
                            | "li"
                            | "main"
                            | "nav"
                            | "ol"
                            | "p"
                            | "pre"
                            | "section"
                            | "summary"
                            | "table"
                            | "td"
                            | "th"
                            | "tr"
                            | "ul"
                    );
                    if is_block {
                        self.flush();
                        stack.push(Work::Flush);
                    }
                    let kind = if matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6") {
                        TextKind::Heading
                    } else if tag == "blockquote" || inherited == TextKind::Quote {
                        TextKind::Quote
                    } else {
                        inherited
                    };
                    for child in el.children().rev() {
                        match child.value() {
                            Node::Text(t) => stack.push(Work::Text(t, kind)),
                            Node::Element(_) => {
                                if let Some(child_el) = ElementRef::wrap(child) {
                                    stack.push(Work::El(child_el, kind));
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn add_image(&mut self, el: ElementRef<'_>) -> Result<(), ArticleParseError> {
        let node = el.value();
        let mut selected = None;
        for attr in ["data-src", "data-original", "data-lazy-src", "src"] {
            if let Some(raw) = node.attr(attr)
                && let Some(url) = safe_https_url(raw)
            {
                selected = Some(url);
                break;
            }
        }
        if selected.is_none()
            && let Some(srcset) = node.attr("srcset")
        {
            for candidate in srcset
                .split(',')
                .filter_map(|part| part.split_whitespace().next())
            {
                if let Some(url) = safe_https_url(candidate) {
                    selected = Some(url);
                    break;
                }
            }
        }
        let Some(url) = selected else {
            return Ok(());
        };
        if self.image_count >= MAX_HTML_IMAGES {
            return Err(ArticleParseError);
        }
        self.image_count += 1;
        let digest = hex::encode(Sha256::digest(url.as_bytes()));
        let id = format!("image-{}", &digest[..20]);
        let caption = normalize_text(node.attr("alt").unwrap_or_default());
        self.blocks.push(SourceBlock::Image {
            image: ArticleImage { id, url, caption },
        });
        Ok(())
    }
}

fn safe_https_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_IMAGE_URL_BYTES {
        return None;
    }
    let normalized = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_owned()
    };
    let parsed = Url::parse(&normalized).ok()?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    Some(parsed.into())
}

fn push_normalized(out: &mut String, text: &str) {
    for ch in text.chars() {
        if ch.is_whitespace() || ch == '\u{00a0}' {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
        } else if ch != '\u{200b}' && ch != '\u{feff}' {
            out.push(ch);
        }
    }
}

fn normalize_text(text: &str) -> String {
    let mut out = String::new();
    push_normalized(&mut out, text);
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_quotes_images_and_skips_hidden_nodes() {
        let html = r#"
            <div id="js_content">
                <h2>Chapter One</h2>
                <p style="display: none">Hidden text</p>
                <blockquote>A memorable quote.</blockquote>
                <figure>
                    <img data-src="https://example.com/pic.jpg" alt="Alt"/>
                    <figcaption>Figure caption</figcaption>
                </figure>
                <p>Body paragraph.</p>
            </div>
        "#;
        let doc = ArticleDocument::parse_checked(html, "").unwrap();
        let blocks = doc.to_rich_blocks();
        assert_eq!(blocks.len(), 4);
        assert_eq!(doc.images().len(), 1);
        assert_eq!(doc.images()[0].caption, "Figure caption");
        assert!(!doc.plain_text().contains("Hidden text"));
        assert!(doc.plain_text().contains("Body paragraph."));
    }
}

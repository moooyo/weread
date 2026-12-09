use std::collections::BTreeSet;

#[cfg(test)]
use scraper::Selector;
use scraper::{ElementRef, Html, node::Node};
use sha2::{Digest, Sha256};
use url::Url;

#[path = "article_style_budget.rs"]
mod style_budget;

pub use style_budget::{StyleLimitError, StyleLimitKind};

/// Borrowed eligibility for one immutable HTML operation. No selector class
/// cache, token Vec, or normalized attribute String is materialized.
pub(crate) struct ArticleStyleWork<'a> {
    budget: style_budget::Budget<'a>,
}

impl Default for ArticleStyleWork<'_> {
    fn default() -> Self {
        Self {
            budget: style_budget::Budget::default(),
        }
    }
}

impl<'a> ArticleStyleWork<'a> {
    pub(crate) fn content_container(
        &mut self,
        document: &'a Html,
    ) -> Result<Option<ElementRef<'a>>, StyleLimitError> {
        // Match the exact pinned Html::select storage order, including its
        // attached-parent gate. This is a union, not a global ID priority.
        for node in document.tree.nodes() {
            let Some(element) = ElementRef::wrap(node) else {
                continue;
            };
            if element.parent().is_none() {
                continue;
            }
            let value = element.value();
            // Pinned scraper has_id uses the first local-name ID irrespective
            // of namespace. The fixed ten-byte comparison needs no ID cache.
            let id: Option<&str> = value
                .attrs
                .iter()
                .find(|(name, _)| name.local.as_ref() == "id")
                .map(|(_, value)| &**value);
            if id == Some("js_content") {
                return Ok(Some(element));
            }
            // Selector matching in scraper 0.24.0 fixes NoQuirks, even when
            // Html.quirks_mode differs. Keep exact case-sensitive membership
            // over every local-name class attribute, as Element.classes does.
            for (name, classes) in value.attrs.iter() {
                if name.local.as_ref() == "class" && self.budget.container_class(classes)? {
                    return Ok(Some(element));
                }
            }
        }
        Ok(None)
    }

    pub(crate) fn suppresses(&mut self, style: &'a str) -> Result<bool, StyleLimitError> {
        self.budget.suppresses(style)
    }

    pub(crate) fn suppressed_class(&mut self, classes: &'a str) -> Result<bool, StyleLimitError> {
        self.budget.collector_class(classes)
    }
}

#[path = "article_image_budget.rs"]
mod image_budget;

pub use image_budget::{ImageLimitError, ImageLimitKind};

#[derive(Debug, thiserror::Error)]
pub enum ArticleParseError {
    #[error(transparent)]
    Style(#[from] StyleLimitError),
    #[error(transparent)]
    Image(#[from] ImageLimitError),
}

#[cfg(test)]
pub(crate) fn image_work_preflight(images: &[ArticleImage]) -> Result<(), ImageLimitError> {
    image_budget::image_work_preflight(images)
}

#[cfg(test)]
pub(crate) use style_budget::Limits as StyleTestLimits;

#[cfg(test)]
pub(crate) use image_budget::Limits as ImageTestLimits;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArticleImage {
    pub id: String,
    pub url: String,
    pub caption: String,
}

/// A DOM image occurrence mapped to a Unicode scalar boundary in cached text.
/// `source` is the decoded attribute identity, not an approved fetch URL.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AnchoredImage {
    pub id: String,
    pub source: String,
    pub anchor: Option<u32>,
    pub caption: String,
}

/// A rejected mapping never returns a truncated occurrence list or a chosen
/// caption alternative. These counters describe admitted work, not total heap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorLimitKind {
    Occurrences,
    Events,
    Edges,
    MatchingWork,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnchorUsage {
    pub occurrences: usize,
    pub events: usize,
    pub edges: usize,
    pub matching_work: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("image anchor {kind:?} exceeds its budget (limit {limit})")]
pub struct AnchorLimitError {
    pub kind: AnchorLimitKind,
    pub usage: AnchorUsage,
    pub requested: usize,
    pub limit: usize,
}

#[derive(Clone, Copy)]
struct AnchorLimits {
    occurrences: usize,
    events: usize,
    edges: usize,
    matching_work: usize,
}

impl Default for AnchorLimits {
    fn default() -> Self {
        Self {
            // Keep the existing chapter-manifest occurrence policy. Event and
            // edge limits independently cover long runs of standalone captions.
            occurrences: 2048,
            events: 16 * 1024,
            edges: 256 * 1024,
            // Unicode scalar units include canonical normalization and full
            // attempted slice lengths, even when comparison can fail early.
            matching_work: 64 * 1024 * 1024,
        }
    }
}

#[derive(Default)]
struct AnchorBudget {
    limits: AnchorLimits,
    usage: AnchorUsage,
}

impl AnchorBudget {
    fn new(limits: AnchorLimits) -> Self {
        Self {
            limits,
            usage: AnchorUsage::default(),
        }
    }

    fn admit(&mut self, kind: AnchorLimitKind, amount: usize) -> Result<(), AnchorLimitError> {
        let (used, limit) = match kind {
            AnchorLimitKind::Occurrences => (self.usage.occurrences, self.limits.occurrences),
            AnchorLimitKind::Events => (self.usage.events, self.limits.events),
            AnchorLimitKind::Edges => (self.usage.edges, self.limits.edges),
            AnchorLimitKind::MatchingWork => (self.usage.matching_work, self.limits.matching_work),
        };
        let Some(next) = used.checked_add(amount).filter(|next| *next <= limit) else {
            return Err(AnchorLimitError {
                kind,
                usage: self.usage,
                requested: amount,
                limit,
            });
        };
        match kind {
            AnchorLimitKind::Occurrences => self.usage.occurrences = next,
            AnchorLimitKind::Events => self.usage.events = next,
            AnchorLimitKind::Edges => self.usage.edges = next,
            AnchorLimitKind::MatchingWork => self.usage.matching_work = next,
        }
        Ok(())
    }

    fn style_error(&self, error: StyleLimitError) -> AnchorLimitError {
        AnchorLimitError {
            kind: AnchorLimitKind::MatchingWork,
            usage: self.usage,
            requested: error.requested,
            limit: error.limit,
        }
    }

    fn image_error(&self, error: ImageLimitError) -> AnchorLimitError {
        AnchorLimitError {
            kind: AnchorLimitKind::MatchingWork,
            usage: self.usage,
            requested: error.requested,
            limit: error.limit,
        }
    }
}

/// Locate book images without changing the canonical text used by positions.
///
/// Text is matched from the beginning in DOM order; an unmatched prefix makes
/// subsequent positions unknown. Whitespace is ignored for matching only, and
/// every returned offset still addresses the original Unicode scalar stream.
/// Figure captions may be present or absent in that stream. Their alternatives
/// are resolved by later text when possible; ambiguous positions remain unknown.
/// Occurrence, event, edge, or matching-work exhaustion rejects the whole mapping.
pub fn image_anchors(
    html: &str,
    canonical_plaintext: &str,
) -> Result<Vec<AnchoredImage>, AnchorLimitError> {
    let document = Html::parse_document(html);
    image_anchors_in_document(&document, canonical_plaintext)
}

/// Reuse a worker's parsed document without changing scalar matching semantics.
pub(crate) fn image_anchors_in_document(
    document: &Html,
    canonical_plaintext: &str,
) -> Result<Vec<AnchoredImage>, AnchorLimitError> {
    image_anchors_in_document_with_limits(document, canonical_plaintext, AnchorLimits::default())
}

fn image_anchors_in_document_with_limits(
    document: &Html,
    canonical_plaintext: &str,
    limits: AnchorLimits,
) -> Result<Vec<AnchoredImage>, AnchorLimitError> {
    let mut collector = AnchorCollector {
        budget: AnchorBudget::new(limits),
        ..AnchorCollector::default()
    };
    collector.visit(document.root_element())?;
    collector.flush();
    collector.materialize_images();
    // Reserve the original scalar stream before allocating its normalized
    // characters and scalar ends. The caller already bounds input bytes.
    collector.budget.admit(
        AnchorLimitKind::MatchingWork,
        canonical_plaintext.chars().count(),
    )?;
    let Some(canonical) = CanonicalMatch::new(canonical_plaintext) else {
        return Ok(collector.images);
    };

    let mut cursors = BTreeSet::from([0usize]);
    let mut steps = Vec::new();
    let mut image_has_prior_text = vec![false; collector.images.len()];
    for event in collector.events {
        let mut edges = Vec::new();
        let image_index = match event {
            AnchorEvent::Text(text) => {
                for cursor in &cursors {
                    collector
                        .budget
                        .admit(AnchorLimitKind::MatchingWork, text.len())?;
                    if let Some(end) = canonical.match_at(*cursor, &text) {
                        collector.budget.admit(AnchorLimitKind::Edges, 1)?;
                        edges.push((*cursor, end));
                    }
                }
                None
            }
            AnchorEvent::Caption(text) => {
                for cursor in &cursors {
                    collector.budget.admit(AnchorLimitKind::Edges, 1)?;
                    edges.push((*cursor, *cursor));
                    collector
                        .budget
                        .admit(AnchorLimitKind::MatchingWork, text.len())?;
                    if let Some(end) = canonical.match_at(*cursor, &text) {
                        collector.budget.admit(AnchorLimitKind::Edges, 1)?;
                        edges.push((*cursor, end));
                    }
                }
                None
            }
            AnchorEvent::Image {
                index,
                has_prior_text,
            } => {
                image_has_prior_text[index] = has_prior_text;
                collector.images[index].anchor =
                    canonical.unique_anchor(cursors.iter().copied(), has_prior_text);
                collector
                    .budget
                    .admit(AnchorLimitKind::Edges, cursors.len())?;
                edges.extend(cursors.iter().map(|cursor| (*cursor, *cursor)));
                Some(index)
            }
        };
        cursors = edges.iter().map(|(_, next)| *next).collect();
        // Optional captions can create many alternatives in pathological HTML.
        // Stop locating new images instead of pruning to an arbitrary position.
        if cursors.len() > 128 {
            cursors.clear();
            edges.clear();
        }
        steps.push(AnchorStep { image_index, edges });
    }

    // A complete alignment resolves captions that look like the next paragraph.
    // If later unrelated text differs, retain only the already proven prefixes.
    if cursors.contains(&canonical.characters.len()) {
        let mut viable = BTreeSet::from([canonical.characters.len()]);
        for step in steps.into_iter().rev() {
            let before: BTreeSet<_> = step
                .edges
                .into_iter()
                .filter_map(|(previous, next)| viable.contains(&next).then_some(previous))
                .collect();
            if let Some(index) = step.image_index {
                collector.images[index].anchor =
                    canonical.unique_anchor(before.iter().copied(), image_has_prior_text[index]);
            }
            viable = before;
        }
    }
    Ok(collector.images)
}

struct CanonicalMatch {
    characters: Vec<char>,
    scalar_ends: Vec<u32>,
    original_length: u32,
}

impl CanonicalMatch {
    fn new(text: &str) -> Option<Self> {
        let mut characters = Vec::new();
        let mut scalar_ends = Vec::new();
        let mut original_length = 0;
        for (index, character) in text.chars().enumerate() {
            original_length = u32::try_from(index.checked_add(1)?).ok()?;
            if match_character(character) {
                characters.push(character);
                scalar_ends.push(original_length);
            }
        }
        Some(Self {
            characters,
            scalar_ends,
            original_length,
        })
    }

    fn match_at(&self, cursor: usize, text: &[char]) -> Option<usize> {
        let end = cursor.checked_add(text.len())?;
        (self.characters.get(cursor..end)? == text).then_some(end)
    }

    fn unique_anchor(
        &self,
        cursors: impl Iterator<Item = usize>,
        has_prior_text: bool,
    ) -> Option<u32> {
        let mut positions = BTreeSet::new();
        for cursor in cursors {
            if cursor == 0 && has_prior_text {
                return None;
            }
            let position = if cursor == 0 {
                0
            } else if cursor == self.characters.len() {
                self.original_length
            } else {
                *self.scalar_ends.get(cursor.checked_sub(1)?)?
            };
            positions.insert(position);
        }
        (positions.len() == 1)
            .then(|| positions.first().copied())
            .flatten()
    }
}

fn match_character(character: char) -> bool {
    !character.is_whitespace() && character != '\u{200b}' && character != '\u{feff}'
}

enum AnchorEvent {
    Text(Vec<char>),
    Caption(Vec<char>),
    Image { index: usize, has_prior_text: bool },
}

struct AnchorStep {
    image_index: Option<usize>,
    edges: Vec<(usize, usize)>,
}

#[derive(Default)]
struct AnchorCollector<'a> {
    budget: AnchorBudget,
    images: Vec<AnchoredImage>,
    events: Vec<AnchorEvent>,
    pending: Vec<char>,
    has_visible_text: bool,
    last_image: Option<usize>,
    styles: style_budget::Budget<'a>,
    image_budget: image_budget::Budget,
    image_fields: Vec<AnchorImageFields<'a>>,
}

struct AnchorImageFields<'a> {
    source: &'a str,
    alt: &'a str,
    caption_override: bool,
}

fn fnv1a_128(bytes: &[u8]) -> u128 {
    const OFFSET: u128 = 0x6c62272e_07bb0142_62b82175_6295c58d;
    const PRIME: u128 = 0x00000000_01000000_00000000_0000013b;
    let mut hash = OFFSET;
    for &byte in bytes {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

impl<'a> AnchorCollector<'a> {
    fn materialize_images(&mut self) {
        // The complete traversal already admitted every image/caption field
        // and count. Only now may any source clone, normalization, or hashing run.
        for (index, (image, fields)) in self.images.iter_mut().zip(&self.image_fields).enumerate() {
            self.image_budget.hash();
            let digest = format!("{:032x}", fnv1a_128(fields.source.as_bytes()));
            image.id = format!("image-{}-{index}", &digest[..20]);
            self.image_budget.input_copy();
            image.source = fields.source.to_owned();
            if !fields.caption_override {
                image.caption = normalize_text(fields.alt);
            }
        }
    }

    fn flush(&mut self) {
        if !self.pending.is_empty() {
            self.events
                .push(AnchorEvent::Text(std::mem::take(&mut self.pending)));
        }
    }

    fn append(&mut self, text: &str) -> Result<(), AnchorLimitError> {
        let previous = self.pending.len();
        for character in text.chars().filter(|character| match_character(*character)) {
            if self.pending.is_empty() {
                // The pending event is paid for before its first scalar is
                // retained; flush only transfers this already admitted vector.
                self.budget.admit(AnchorLimitKind::Events, 1)?;
            }
            self.pending.push(character);
        }
        if self.pending.len() > previous {
            self.has_visible_text = true;
            self.last_image = None;
        }
        Ok(())
    }

    fn visit(&mut self, element: ElementRef<'a>) -> Result<(), AnchorLimitError> {
        enum Work<'node> {
            Element(ElementRef<'node>),
            Text(&'node str),
        }
        let mut pending = vec![Work::Element(element)];
        while let Some(work) = pending.pop() {
            let element = match work {
                Work::Text(text) => {
                    self.append(text)?;
                    continue;
                }
                Work::Element(element) => element,
            };
            if anchor_suppressed(element, &mut self.styles)
                .map_err(|error| self.budget.style_error(error))?
            {
                continue;
            }
            let node = element.value();
            if node.name() == "img" {
                // Repeated sources are separate visible occurrences. Admission
                // precedes hashing and cloning, not the later manifest check.
                self.budget.admit(AnchorLimitKind::Occurrences, 1)?;
                self.image_budget
                    .record()
                    .map_err(|error| self.budget.image_error(error))?;
                self.flush();
                self.last_image = None;
                // Book resource plans use src as their primary identity. Unlike the
                // article renderer, this mapper also accepts raw archive references.
                let source = admitted_anchor_source(node, &mut self.image_budget)
                    .map_err(|error| self.budget.image_error(error))?;
                if let Some(source) = source {
                    self.image_budget
                        .caption(node.attr("alt").map_or(0, str::len))
                        .map_err(|error| self.budget.image_error(error))?;
                    self.budget.admit(AnchorLimitKind::Events, 1)?;
                    let index = self.images.len();
                    self.images.push(AnchoredImage::default());
                    self.image_fields.push(AnchorImageFields {
                        source,
                        alt: node.attr("alt").unwrap_or_default(),
                        caption_override: false,
                    });
                    self.events.push(AnchorEvent::Image {
                        index,
                        has_prior_text: self.has_visible_text,
                    });
                    self.last_image = Some(index);
                }
                continue;
            }
            if node.name() == "figcaption" {
                self.flush();
                let mut raw = String::new();
                let image_budget = self.last_image.is_some().then_some(&mut self.image_budget);
                if !caption_text_with_styles(
                    element,
                    &mut raw,
                    &mut self.budget,
                    &mut self.styles,
                    image_budget,
                )? {
                    continue;
                }
                let caption = normalize_text(&raw);
                let characters: Vec<_> = raw.chars().filter(|c| match_character(*c)).collect();
                if !characters.is_empty() {
                    if let Some(index) = self.last_image.take() {
                        self.images[index].caption = caption;
                        self.image_fields[index].caption_override = true;
                        self.events.push(AnchorEvent::Caption(characters));
                    } else {
                        self.events.push(AnchorEvent::Text(characters));
                    }
                    self.has_visible_text = true;
                }
                continue;
            }
            // Reverse only the iterator; do not copy all siblings into another
            // temporary collection. The LIFO work list preserves DOM order.
            for child in element.children().rev() {
                match child.value() {
                    Node::Text(text) => pending.push(Work::Text(text)),
                    Node::Element(_) => {
                        if let Some(element) = ElementRef::wrap(child) {
                            pending.push(Work::Element(element));
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

/// The old isolated caption test entry still uses the same bounded policy.
/// Production always passes its complete anchor operation's shared budget.
#[cfg(test)]
fn caption_text(
    element: ElementRef<'_>,
    output: &mut String,
    budget: &mut AnchorBudget,
) -> Result<bool, AnchorLimitError> {
    caption_text_with_styles(
        element,
        output,
        budget,
        &mut style_budget::Budget::default(),
        None,
    )
}

fn caption_text_with_styles<'a>(
    element: ElementRef<'a>,
    output: &mut String,
    budget: &mut AnchorBudget,
    styles: &mut style_budget::Budget<'a>,
    mut images: Option<&mut image_budget::Budget>,
) -> Result<bool, AnchorLimitError> {
    enum Work<'node> {
        Element(ElementRef<'node>),
        Text(&'node str),
    }
    let mut pending = vec![Work::Element(element)];
    let mut has_matching_text = false;
    while let Some(work) = pending.pop() {
        let element = match work {
            Work::Text(text) => {
                if let Some(images) = images.as_deref_mut() {
                    images
                        .caption_fragment(output.len(), text.len())
                        .map_err(|error| budget.image_error(error))?;
                }
                if !has_matching_text && text.chars().any(match_character) {
                    // Empty/suppressed captions consume no event. A visible
                    // caption is admitted before copying its first text chunk.
                    budget.admit(AnchorLimitKind::Events, 1)?;
                    has_matching_text = true;
                }
                output.push_str(text);
                continue;
            }
            Work::Element(element) => element,
        };
        if anchor_suppressed(element, styles).map_err(|error| budget.style_error(error))?
            || element.value().name() == "img"
        {
            continue;
        }
        for child in element.children().rev() {
            match child.value() {
                Node::Text(text) => pending.push(Work::Text(text)),
                Node::Element(_) => {
                    if let Some(element) = ElementRef::wrap(child) {
                        pending.push(Work::Element(element));
                    }
                }
                _ => {}
            }
        }
    }
    Ok(has_matching_text)
}

fn anchor_suppressed<'a>(
    element: ElementRef<'a>,
    styles: &mut style_budget::Budget<'a>,
) -> Result<bool, StyleLimitError> {
    let node = element.value();
    if matches!(
        node.name(),
        "head"
            | "script"
            | "style"
            | "noscript"
            | "template"
            | "svg"
            | "canvas"
            | "video"
            | "audio"
            | "iframe"
            | "object"
            | "embed"
            | "mp-video"
            | "mpvoice"
    ) || node.attr("hidden").is_some()
        || node.attr("aria-hidden") == Some("true")
    {
        return Ok(true);
    }
    node.attr("style")
        .map(|style| styles.suppresses(style))
        .transpose()
        .map(|suppressed| suppressed.unwrap_or(false))
}

fn admitted_anchor_source<'a>(
    node: &'a scraper::node::Element,
    images: &mut image_budget::Budget,
) -> Result<Option<&'a str>, ImageLimitError> {
    for name in ["src", "data-src", "data-original", "data-lazy-src"] {
        if let Some(raw) = node.attr(name) {
            // Admit the original borrowed span before trim can scan it.
            images.url(raw)?;
            let source = raw.trim();
            if !source.is_empty() {
                return Ok(Some(source));
            }
        }
    }
    Ok(None)
}

/// Source planning prepays the same actual anchor style reads before image
/// acquisition. It neither creates anchors nor changes reference visibility.
pub(crate) fn check_anchor_preparation_work(document: &Html) -> Result<(), ArticleParseError> {
    let mut styles = style_budget::Budget::default();
    let mut images = image_budget::Budget::default();
    let root = *document.root_element();
    let mut current = Some(root);
    while let Some(node) = current {
        let skip_children = if let Some(element) = ElementRef::wrap(node) {
            if anchor_suppressed(element, &mut styles)? {
                true
            } else if element.value().name() == "img" {
                images.record()?;
                let value = element.value();
                let source = admitted_anchor_source(value, &mut images)?;
                if source.is_some() {
                    images.caption(value.attr("alt").map_or(0, str::len))?;
                }
                true
            } else {
                false
            }
        } else {
            true
        };
        if !skip_children {
            if let Some(child) = node.first_child() {
                current = Some(child);
                continue;
            }
        }
        // Keep constant scratch. Across this complete walk each parent edge
        // is followed once, rather than restarting an ancestor search per node.
        let mut finished = node;
        current = loop {
            if finished == root {
                break None;
            }
            if let Some(sibling) = finished.next_sibling() {
                break Some(sibling);
            }
            finished = finished
                .parent()
                .expect("A borrowed anchor style node remains below its root");
        };
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TextKind {
    #[default]
    Paragraph,
    Heading,
    Quote,
}

#[derive(Clone, Debug)]
enum SourceBlock {
    Text { kind: TextKind, text: String },
    Image { image: ArticleImage },
}

enum StagedBlock<'a> {
    Text {
        kind: TextKind,
        text: String,
    },
    Image {
        element: ElementRef<'a>,
        ordinal: usize,
    },
    Caption {
        element: ElementRef<'a>,
        kind: TextKind,
    },
}

struct ImageInput<'a> {
    urls: Vec<image_budget::AdmittedUrl<'a>>,
    alt: &'a str,
}

struct ReadyImage {
    url: String,
    caption: String,
}

#[derive(Clone, Debug, Default)]
pub struct ArticleDocument {
    blocks: Vec<SourceBlock>,
    /// Media is intentionally left to the original article on the phone.
    pub media_count: usize,
}

impl ArticleDocument {
    /// Extract document flow once, without re-reading every nested paragraph.
    #[cfg(test)]
    pub fn parse(html: &str, fallback_text: &str) -> Self {
        Self::parse_checked(html, fallback_text).expect("Admit the ordinary article fixture")
    }

    /// A style or image capacity error publishes no partial document or fallback text.
    pub fn parse_checked(html: &str, fallback_text: &str) -> Result<Self, ArticleParseError> {
        let document = Html::parse_document(html);
        let mut styles = ArticleStyleWork::default();
        let container = styles
            .content_container(&document)?
            .unwrap_or_else(|| document.root_element());
        let mut collector = Collector::new(styles);
        collector.visit(container, TextKind::Paragraph)?;
        collector.flush();
        let media_count = collector.media_count;
        let mut blocks = collector.finish_images()?;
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
            media_count,
        })
    }

    pub fn images(&self) -> Vec<ArticleImage> {
        let mut seen = std::collections::HashSet::new();
        let mut images = Vec::new();
        for block in &self.blocks {
            let SourceBlock::Image { image } = block else {
                continue;
            };
            if seen.insert(image.id.as_str()) {
                images.push(image.clone());
            }
        }
        images
    }

    pub fn image(&self, id_or_url: &str) -> Option<&ArticleImage> {
        self.blocks.iter().find_map(|block| match block {
            SourceBlock::Image { image } if image.id == id_or_url || image.url == id_or_url => {
                Some(image)
            }
            _ => None,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Project parsed article/chapter blocks into `kindle_text_layout::RichBlock`
    /// items preserving headings, blockquotes, paragraphs, and inline image slots.
    pub fn to_rich_blocks(&self) -> Vec<kindle_text_layout::RichBlock> {
        use kindle_text_layout::{RichBlock, SpanStyle, StyledSpan};

        let mut out = Vec::with_capacity(self.blocks.len());
        for block in &self.blocks {
            match block {
                SourceBlock::Text {
                    kind: TextKind::Heading,
                    text,
                } => {
                    if !text.trim().is_empty() {
                        out.push(RichBlock::Heading {
                            level: 2,
                            text: text.clone(),
                        });
                    }
                }
                SourceBlock::Text {
                    kind: TextKind::Quote,
                    text,
                } => {
                    if !text.trim().is_empty() {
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
                }
                SourceBlock::Text {
                    kind: TextKind::Paragraph,
                    text,
                } => {
                    if !text.trim().is_empty() {
                        out.push(RichBlock::Paragraph {
                            text: text.clone(),
                            spans: Vec::new(),
                            indent_em: 2.0,
                            quote_bar: false,
                        });
                    }
                }
                SourceBlock::Image { image } => {
                    out.push(RichBlock::Image {
                        image_id: image.id.clone(),
                        width_px: 640,
                        height_px: 420,
                        caption: (!image.caption.is_empty()).then(|| image.caption.clone()),
                    });
                }
            }
        }
        out
    }

    pub fn plain_text(&self) -> String {
        let mut result = String::new();
        let mut first = true;
        for block in &self.blocks {
            if let SourceBlock::Text { text, .. } = block {
                if !first {
                    result.push('\n');
                }
                result.push_str(text);
                first = false;
            }
        }
        result
    }
}


struct Collector<'a> {
    blocks: Vec<StagedBlock<'a>>,
    pending: String,
    pending_kind: TextKind,
    media_count: usize,
    styles: ArticleStyleWork<'a>,
    image_budget: image_budget::Budget,
}

impl<'a> Collector<'a> {
    fn new(styles: ArticleStyleWork<'a>) -> Self {
        Self {
            blocks: Vec::new(),
            pending: String::new(),
            pending_kind: TextKind::default(),
            media_count: 0,
            styles,
            image_budget: image_budget::Budget::default(),
        }
    }

    fn flush(&mut self) {
        if self.pending.trim().is_empty() {
            self.pending.clear();
            return;
        }
        let text = self.pending.trim().to_owned();
        self.pending.clear();
        self.blocks.push(StagedBlock::Text {
            kind: self.pending_kind,
            text,
        });
    }

    fn append(&mut self, text: &str, kind: TextKind) {
        if kind != self.pending_kind {
            self.flush();
            self.pending_kind = kind;
        }
        for character in text.chars() {
            if character.is_whitespace() || character == '\u{00a0}' {
                if !self.pending.is_empty() && !self.pending.ends_with(' ') {
                    self.pending.push(' ');
                }
            } else if character != '\u{200b}' && character != '\u{feff}' {
                self.pending.push(character);
            }
        }
    }

    fn visit(
        &mut self,
        element: ElementRef<'a>,
        inherited: TextKind,
    ) -> Result<(), ArticleParseError> {
        enum Work<'node> {
            Element(ElementRef<'node>, TextKind),
            Text(&'node str, TextKind),
            Flush,
        }
        let mut pending = vec![Work::Element(element, inherited)];
        while let Some(work) = pending.pop() {
            let (element, inherited) = match work {
                Work::Text(text, kind) => {
                    self.append(text, kind);
                    continue;
                }
                Work::Flush => {
                    self.flush();
                    continue;
                }
                Work::Element(element, inherited) => (element, inherited),
            };
            let node = element.value();
            let tag = node.name();
            if matches!(
                tag,
                "head" | "script" | "style" | "noscript" | "template" | "svg" | "canvas"
            ) || node.attr("hidden").is_some()
                || node.attr("aria-hidden") == Some("true")
                || node.attr("id") == Some("activity-name")
            {
                continue;
            }
            if let Some(classes) = node.attr("class") {
                if self.styles.suppressed_class(classes)? {
                    continue;
                }
            }
            if let Some(style) = node.attr("style") {
                if self.styles.suppresses(style)? {
                    continue;
                }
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
                self.add_image(element)?;
                continue;
            }
            if tag == "figcaption" {
                self.flush();
                self.blocks.push(StagedBlock::Caption {
                    element,
                    kind: inherited,
                });
                continue;
            }
            if tag == "br" {
                self.flush();
                continue;
            }
            let block = matches!(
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
            if block {
                self.flush();
                // This exit action runs after the complete subtree. Keeping it
                // on the heap preserves block boundaries without Rust recursion.
                pending.push(Work::Flush);
            }
            let kind = if matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6") {
                TextKind::Heading
            } else if tag == "blockquote" || inherited == TextKind::Quote {
                TextKind::Quote
            } else {
                inherited
            };
            for child in element.children().rev() {
                match child.value() {
                    Node::Text(text) => pending.push(Work::Text(text, kind)),
                    Node::Element(_) => {
                        if let Some(element) = ElementRef::wrap(child) {
                            pending.push(Work::Element(element, kind));
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn add_image(&mut self, element: ElementRef<'a>) -> Result<(), ArticleParseError> {
        let ordinal = self.image_budget.records();
        self.image_budget.record()?;
        self.blocks.push(StagedBlock::Image { element, ordinal });
        Ok(())
    }

    fn finish_images(mut self) -> Result<Vec<SourceBlock>, ArticleParseError> {
        let mut blocks = Vec::with_capacity(self.blocks.len());
        let mut inputs = Vec::with_capacity(self.image_budget.records());
        let mut potential_image = false;
        // Inspect all borrowed candidate fields before any URI parser, URL
        // clone, caption conversion, SHA, or output/index materialization.
        for block in &self.blocks {
            match block {
                StagedBlock::Text { .. } => potential_image = false,
                StagedBlock::Image { element, .. } => {
                    potential_image = true;
                    let node = element.value();
                    let mut urls = Vec::new();
                    for name in ["data-src", "data-original", "data-lazy-src", "src"] {
                        if let Some(raw) = node.attr(name) {
                            urls.push(self.image_budget.url(raw)?);
                        }
                    }
                    if let Some(set) = node.attr("srcset") {
                        self.image_budget.srcset(set.len())?;
                        for raw in set
                            .split(',')
                            .filter_map(|part| part.split_whitespace().next())
                        {
                            urls.push(self.image_budget.url(raw)?);
                        }
                    }
                    let alt = node.attr("alt").unwrap_or_default();
                    let size = node.attr("data-size").unwrap_or_default();
                    self.image_budget.caption(alt.len())?;
                    self.image_budget.conversion(size.len())?;
                    inputs.push(ImageInput { urls, alt });
                }
                StagedBlock::Caption { element, .. } if potential_image => {
                    let bytes = element
                        .text()
                        .try_fold(0usize, |used, text| used.checked_add(text.len()))
                        .ok_or(ImageLimitError {
                            kind: ImageLimitKind::Caption,
                            used: 0,
                            requested: usize::MAX,
                            limit: 16 * 1024,
                        })?;
                    self.image_budget.caption(bytes)?;
                }
                StagedBlock::Caption { .. } => {}
            }
        }
        let mut ready = Vec::with_capacity(inputs.len());
        for input in inputs {
            let mut selected = None;
            for url in input.urls {
                if let Some(url) = safe_image_url(&url, &mut self.image_budget)? {
                    selected = Some(url);
                    break;
                }
            }
            if let Some(url) = selected {
                let caption = normalize_text(input.alt);
                ready.push(Some(ReadyImage { url, caption }));
            } else {
                ready.push(None);
            }
        }
        for block in self.blocks {
            match block {
                StagedBlock::Text { kind, text } => {
                    blocks.push(SourceBlock::Text { kind, text });
                }
                StagedBlock::Image { ordinal, .. } => {
                    let Some(image) = ready[ordinal].take() else {
                        continue;
                    };
                    self.image_budget.hash();
                    let digest = hex::encode(Sha256::digest(image.url.as_bytes()));
                    let id = format!("image-{}", &digest[..20]);
                    blocks.push(SourceBlock::Image {
                        image: ArticleImage {
                            id,
                            url: image.url,
                            caption: image.caption,
                        },
                    });
                }
                StagedBlock::Caption { element, kind } => {
                    let mut raw = String::new();
                    for text in element.text() {
                        raw.push_str(text);
                    }
                    let caption = normalize_text(&raw);
                    if let Some(SourceBlock::Image { image }) = blocks.last_mut() {
                        if !caption.is_empty() {
                            image.caption = caption;
                        }
                    } else if !caption.is_empty() {
                        blocks.push(SourceBlock::Text {
                            kind,
                            text: caption,
                        });
                    }
                }
            }
        }
        Ok(blocks)
    }
}

fn safe_image_url(
    token: &image_budget::AdmittedUrl<'_>,
    budget: &mut image_budget::Budget,
) -> Result<Option<String>, ArticleParseError> {
    let value = token.raw().trim();
    if value.is_empty() {
        return Ok(None);
    }
    budget.input_copy();
    let normalized = if value.starts_with("//") {
        format!("https:{value}")
    } else {
        value.to_owned()
    };
    budget.parse();
    let Ok(parsed) = Url::parse(&normalized) else {
        return Ok(None);
    };
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Ok(None);
    }
    budget.normalized(parsed.as_str(), token)?;
    budget.output_copy();
    Ok(Some(parsed.as_str().to_owned()))
}

fn normalize_text(text: &str) -> String {
    let mut result = String::new();
    for character in text.chars() {
        if character.is_whitespace() || character == '\u{00a0}' {
            if !result.is_empty() && !result.ends_with(' ') {
                result.push(' ');
            }
        } else if character != '\u{200b}' && character != '\u{feff}' {
            result.push(character);
        }
    }
    result.trim().to_owned()
}

#[cfg(test)]
#[path = "article_deep_tests.rs"]
mod deep_tests;

#[cfg(test)]
#[path = "article_anchor_budget_tests.rs"]
mod anchor_budget_tests;

#[cfg(test)]
#[path = "article_style_budget_tests.rs"]
pub(crate) mod style_budget_tests;

#[cfg(test)]
#[path = "article_image_budget_tests.rs"]
pub(crate) mod image_budget_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_blocks_are_extracted_once_in_document_order() {
        let document = ArticleDocument::parse(
            "<div><p>First <strong>paragraph</strong>.</p><div><p>Second paragraph.</p></div></div>",
            "unused fallback",
        );
        assert_eq!(document.plain_text(), "First paragraph.\nSecond paragraph.");
    }

    #[test]
    fn executable_hidden_and_media_content_is_not_rendered() {
        let document = ArticleDocument::parse(
            "<script>secret()</script><style>.x{}</style><p hidden>hidden</p><p style='display: none'>hidden2</p><video>video fallback</video><audio>audio fallback</audio><p>Visible &amp; readable.</p>",
            "",
        );
        assert_eq!(document.plain_text(), "Visible & readable.");
        assert_eq!(document.media_count, 2);
    }

    #[test]
    fn content_container_excludes_the_web_page_shell() {
        let document = ArticleDocument::parse(
            "<h1 id='activity-name'>Title handled by app</h1><p>web chrome</p><div id='js_content'><h2>A heading</h2><p>Body</p><blockquote><p>A quotation</p></blockquote></div><footer>web footer</footer>",
            "",
        );
        assert_eq!(document.plain_text(), "A heading\nBody\nA quotation");
        let rich = document.to_rich_blocks();
        assert!(rich.iter().any(|b| matches!(b, kindle_text_layout::RichBlock::Heading { .. })));
        assert!(rich.iter().any(|b| matches!(b, kindle_text_layout::RichBlock::Paragraph { quote_bar: true, .. })));
    }

    #[test]
    fn unsafe_images_are_rejected_and_protocol_relative_https_is_supported() {
        let document = ArticleDocument::parse(
            "<img src='javascript:alert(1)'><img src='file:///etc/passwd'><img src='data:image/png;base64,abc'><img src='http://example.com/insecure.png'><img data-src='//example.com/secure.png'>",
            "",
        );
        assert_eq!(document.images().len(), 1);
        assert_eq!(document.images()[0].url, "https://example.com/secure.png");
    }

    #[test]
    fn malformed_or_empty_html_uses_plain_text_without_losing_unicode() {
        let fallback = "\u{6843}\u{82b1}\u{6e90}\u{8bb0}\n\u{6b63}\u{6587}\u{3002}";
        let document = ArticleDocument::parse("<script>only script</script>", fallback);
        assert_eq!(document.plain_text(), fallback);
        assert!(ArticleDocument::parse("", "").is_empty());
    }

    #[test]
    fn image_anchor_offsets_address_original_unicode_scalars() {
        let text = "\u{7532} & \u{1f642}\u{4e59}";
        let images = image_anchors(
            "<p>\u{7532}<span> &amp; </span>\u{1f642}<img src='../images/a&amp;b.png'>\u{4e59}</p>",
            text,
        )
        .unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].source, "../images/a&b.png");
        assert_eq!(images[0].anchor, Some(5));
        assert_eq!(text.chars().nth(5), Some('\u{4e59}'));
    }

    #[test]
    fn image_anchor_keeps_raw_sources_without_weakening_article_url_rules() {
        let html = "<img src='../archive/plot.png?x=1&amp;y=2' data-src='https://example.com/other.png'><img data-src='relative-lazy.png'>";
        let images = image_anchors(html, "").unwrap();
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].source, "../archive/plot.png?x=1&y=2");
        assert_eq!(images[1].source, "relative-lazy.png");
        assert!(images.iter().all(|image| image.anchor == Some(0)));
        let article = ArticleDocument::parse("<img src='../archive/plot.png'>", "");
        assert!(article.images().is_empty());
    }

    #[test]
    fn image_anchor_leading_and_trailing_occurrences_have_distinct_ids() {
        let text = " \nA\u{1f642} \n";
        let html = "<img src='same.png'><p>A\u{1f642}</p><img src='same.png'>";
        let images = image_anchors(html, text).unwrap();
        assert_eq!(images[0].anchor, Some(0));
        assert_eq!(images[1].anchor, Some(text.chars().count() as u32));
        assert_eq!(images[0].source, images[1].source);
        assert_ne!(images[0].id, images[1].id);
        assert_eq!(images, image_anchors(html, text).unwrap());
    }

    #[test]
    fn image_anchor_repeated_paragraphs_advance_monotonically() {
        let images = image_anchors(
            "<p>Same</p><img src='first.png'><p>Same</p><img src='last.png'>",
            "Same\nSame",
        )
        .unwrap();
        assert_eq!(images[0].anchor, Some(4));
        assert_eq!(images[1].anchor, Some(9));
    }

    #[test]
    fn image_anchor_never_searches_ahead_after_a_missing_prefix() {
        let images = image_anchors(
            "<p>Missing prefix</p><img src='first.png'><p>Known</p><img src='last.png'>",
            "Known",
        )
        .unwrap();
        assert!(images.iter().all(|image| image.anchor.is_none()));
        assert_eq!(
            image_anchors("<p>Before</p><img src='last.png'>", "").unwrap()[0].anchor,
            None
        );
    }

    #[test]
    fn image_anchor_retains_proven_prefixes_when_later_text_differs() {
        let images = image_anchors(
            "<p>Before</p><img src='first.png'><p>Changed</p><img src='last.png'>",
            "Before\nAfter",
        )
        .unwrap();
        assert_eq!(images[0].anchor, Some(6));
        assert_eq!(images[1].anchor, None);
    }

    #[test]
    fn image_anchor_captions_can_be_included_or_omitted_from_canonical_text() {
        let html = "<p>Before</p><figure><img src='first.png' alt='Fallback'><figcaption>A <em>caption</em></figcaption></figure><p>After</p><img src='last.png'>";
        for text in ["Before\nA caption\nAfter", "Before\nAfter"] {
            let images = image_anchors(html, text).unwrap();
            assert_eq!(images[0].anchor, Some(6));
            assert_eq!(images[0].caption, "A caption");
            assert_eq!(images[1].anchor, Some(text.chars().count() as u32));
        }
    }

    #[test]
    fn image_anchor_later_text_disambiguates_repeated_caption_content() {
        let html = "<p>A</p><figure><img src='first.png'><figcaption>B</figcaption></figure><img src='middle.png'><p>B</p><img src='last.png'>";
        let omitted = image_anchors(html, "AB").unwrap();
        assert_eq!(omitted[1].anchor, Some(1));
        assert_eq!(omitted[2].anchor, Some(2));
        let included = image_anchors(html, "ABB").unwrap();
        assert_eq!(included[1].anchor, Some(2));
        assert_eq!(included[2].anchor, Some(3));
    }

    #[test]
    fn image_anchor_does_not_choose_an_ambiguous_caption_path() {
        let images = image_anchors(
            "<p>A</p><figure><img src='first.png'><figcaption>B</figcaption></figure><img src='middle.png'><p>Missing</p>",
            "AB",
        ).unwrap();
        assert_eq!(images[0].anchor, Some(1));
        assert_eq!(images[1].anchor, None);
    }

    #[test]
    fn image_anchor_omits_nonvisible_text_and_hidden_images() {
        let images = image_anchors(
            "<head><title>Shell</title></head><script>hidden</script><p hidden>Hidden</p><img hidden src='hidden.png'><p>Visible</p><img src='visible.png'>",
            "Visible",
        ).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].source, "visible.png");
        assert_eq!(images[0].anchor, Some(7));
    }
}

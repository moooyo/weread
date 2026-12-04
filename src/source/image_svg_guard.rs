//! Resource-checked SVG ancestry equivalent to the locked "svg image" selector.

use scraper::{ElementRef, Html};

use super::{Result, SourceError};

const MAX_GUARD_WORK: usize = 64 * 1024 * 1024;
const MAX_GUARD_METADATA: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub work_bytes: usize,
    pub metadata_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            work_bytes: MAX_GUARD_WORK,
            metadata_bytes: MAX_GUARD_METADATA,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    pub nodes: usize,
    pub elements: usize,
    pub work_bytes: usize,
    pub metadata_bytes: usize,
    pub element_visits: usize,
    pub child_inspections: usize,
    pub svg_images: usize,
}

struct Visit<'a> {
    element: ElementRef<'a>,
    svg_ancestor: bool,
}

pub(super) fn count_svg_images(document: &Html) -> Result<usize> {
    #[cfg(test)]
    let limits = super::image_svg_guard_tests::configured_limits().unwrap_or_default();
    #[cfg(not(test))]
    let limits = Limits::default();
    count_with_limits(document, limits)
}

fn count_with_limits(document: &Html, limits: Limits) -> Result<usize> {
    let ceiling = Limits::default();
    let limits = Limits {
        work_bytes: limits.work_bytes.min(ceiling.work_bytes),
        metadata_bytes: limits.metadata_bytes.min(ceiling.metadata_bytes),
    };
    let mut usage = Usage::default();
    let admitted = (|| -> Result<()> {
        for node in document.tree.nodes() {
            usage.work_bytes = add(usage.work_bytes, 8)?;
            if usage.work_bytes > limits.work_bytes {
                return Err(SourceError::ResponseTooLarge);
            }
            usage.nodes = add(usage.nodes, 1)?;
            if node.value().is_element() {
                usage.elements = add(usage.elements, 1)?;
            }
        }
        usage.metadata_bytes = add(
            std::mem::size_of::<Vec<Visit<'_>>>(),
            mul(add(usage.elements, 4)?, std::mem::size_of::<Visit<'_>>())?,
        )?;
        if usage.metadata_bytes > limits.metadata_bytes {
            return Err(SourceError::ResponseTooLarge);
        }
        Ok(())
    })();
    observe_preflight(usage, admitted.is_ok());
    admitted?;

    let mut pending = Vec::with_capacity(usage.elements);
    for node in document.tree.nodes() {
        let Some(element) = ElementRef::wrap(node) else {
            continue;
        };
        if element.parent().and_then(ElementRef::wrap).is_none() {
            pending.push(Visit {
                element,
                svg_ancestor: false,
            });
        }
    }
    observe_build(usage.elements, pending.capacity());
    while let Some(visit) = pending.pop() {
        usage.element_visits = add(usage.element_visits, 1)?;
        // Match `svg image` across namespaces without crossing non-element
        // document/fragment roots.
        if visit.svg_ancestor
            && visit.element.value().name() == "image"
            && visit.element.parent().is_some()
        {
            usage.svg_images = add(usage.svg_images, 1)?;
        }
        let svg_ancestor = visit.svg_ancestor || visit.element.value().name() == "svg";
        for child in visit.element.children().rev() {
            usage.child_inspections = add(usage.child_inspections, 1)?;
            if let Some(element) = ElementRef::wrap(child) {
                pending.push(Visit {
                    element,
                    svg_ancestor,
                });
            }
        }
    }
    observe_complete(usage);
    Ok(usage.svg_images)
}

fn add(left: usize, right: usize) -> Result<usize> {
    left.checked_add(right).ok_or(SourceError::ResponseTooLarge)
}

fn mul(left: usize, right: usize) -> Result<usize> {
    left.checked_mul(right).ok_or(SourceError::ResponseTooLarge)
}

fn observe_preflight(usage: Usage, admitted: bool) {
    #[cfg(test)]
    super::image_svg_guard_tests::observe_preflight(usage, admitted);
    #[cfg(not(test))]
    let _ = (usage, admitted);
}

fn observe_build(elements: usize, capacity: usize) {
    #[cfg(test)]
    super::image_svg_guard_tests::observe_build(elements, capacity);
    #[cfg(not(test))]
    let _ = (elements, capacity);
}

fn observe_complete(usage: Usage) {
    #[cfg(test)]
    super::image_svg_guard_tests::observe_complete(usage);
    #[cfg(not(test))]
    let _ = usage;
}

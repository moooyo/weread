//! Initialization allowances for font payloads, face counts, reads, and inventories.

use std::{
    io::Read,
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
};

pub(super) use kindle_fonts::budget::{
    FontLimitError, FontLimits, MAX_FAMILY_BYTES, MAX_VARIATION_AXES,
};
#[cfg(test)]
pub(super) use kindle_fonts::budget::FontUsage;

pub(super) struct FontBudget {
    inner: kindle_fonts::budget::FontBudget,
    #[cfg(test)]
    pub metric_copies: usize,
    #[cfg(test)]
    pub shared_registrations: usize,
    #[cfg(test)]
    pub temporary_registrations: usize,
}

impl Default for FontBudget {
    fn default() -> Self {
        Self::new(FontLimits::default())
    }
}

impl FontBudget {
    pub fn new(limits: FontLimits) -> Self {
        Self {
            inner: kindle_fonts::budget::FontBudget::new(limits),
            #[cfg(test)]
            metric_copies: 0,
            #[cfg(test)]
            shared_registrations: 0,
            #[cfg(test)]
            temporary_registrations: 0,
        }
    }
}

impl Deref for FontBudget {
    type Target = kindle_fonts::budget::FontBudget;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for FontBudget {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

fn map_budget_error(err: kindle_fonts::budget::FontBudgetError) -> anyhow::Error {
    match err {
        kindle_fonts::budget::FontBudgetError::Limit(limit) => limit.into(),
        kindle_fonts::budget::FontBudgetError::Io(io) => io.into(),
    }
}

/// The extra byte distinguishes an exact boundary from a growing/oversized file.
pub(super) fn read_font_payload(
    reader: impl Read,
    maximum: u64,
    budget: &mut FontBudget,
) -> anyhow::Result<Vec<u8>> {
    kindle_fonts::budget::read_font_payload(reader, maximum, &mut budget.inner)
        .map_err(map_budget_error)
}

pub(super) fn font_inventory(directory: &Path, limits: FontLimits) -> anyhow::Result<Vec<PathBuf>> {
    kindle_fonts::budget::font_inventory(directory, limits).map_err(map_budget_error)
}

//! Initialization allowances for font payloads, face counts, reads, and inventories.

use std::{
    fmt, fs,
    io::Read,
    path::{Path, PathBuf},
};

pub(super) const MAX_FAMILY_BYTES: usize = 4096;
pub(super) const MAX_VARIATION_AXES: usize = 64;

#[derive(Clone, Copy)]
pub(super) struct FontLimits {
    pub per_file_faces: usize,
    pub faces: usize,
    pub payload_and_metrics: usize,
    pub read_work: usize,
    pub inventory_entries: usize,
    pub inventory_path_bytes: usize,
}

impl Default for FontLimits {
    fn default() -> Self {
        Self {
            per_file_faces: 16,
            faces: 128,
            payload_and_metrics: 256 * 1024 * 1024,
            read_work: 128 * 1024 * 1024,
            inventory_entries: 256,
            inventory_path_bytes: 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct FontUsage {
    pub faces: usize,
    pub payload_and_metrics: usize,
    pub read_work: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FontLimitError {
    Faces,
    Payload,
    Metadata,
    ReadWork,
    Inventory,
}

impl fmt::Display for FontLimitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Faces => "font face allowance is exhausted",
            Self::Payload => "font payload and metric-copy allowance is exhausted",
            Self::Metadata => "font metadata allowance is exhausted",
            Self::ReadWork => "font initialization read-work allowance is exhausted",
            Self::Inventory => "font directory inventory allowance is exhausted",
        })
    }
}

impl std::error::Error for FontLimitError {}

pub(super) struct FontBudget {
    pub limits: FontLimits,
    usage: FontUsage,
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
            limits,
            usage: FontUsage::default(),
            #[cfg(test)]
            metric_copies: 0,
            #[cfg(test)]
            shared_registrations: 0,
            #[cfg(test)]
            temporary_registrations: 0,
        }
    }

    /// Reserve before parsing metadata, copying any metrics, or registering a
    /// source globally. Failed attempts and overwritten sources are not refunded.
    pub fn reserve_font(&mut self, bytes: usize, raw_faces: usize) -> Result<(), FontLimitError> {
        if raw_faces == 0 || raw_faces > self.limits.per_file_faces {
            return Err(FontLimitError::Faces);
        }
        let faces = self
            .usage
            .faces
            .checked_add(raw_faces)
            .filter(|faces| *faces <= self.limits.faces)
            .ok_or(FontLimitError::Faces)?;
        let copies = raw_faces
            .checked_add(1)
            .and_then(|count| bytes.checked_mul(count))
            .ok_or(FontLimitError::Payload)?;
        let payload_and_metrics = self
            .usage
            .payload_and_metrics
            .checked_add(copies)
            .filter(|bytes| *bytes <= self.limits.payload_and_metrics)
            .ok_or(FontLimitError::Payload)?;
        self.usage.faces = faces;
        self.usage.payload_and_metrics = payload_and_metrics;
        Ok(())
    }

    pub fn can_read_file(&self, bytes: usize) -> bool {
        bytes
            .checked_mul(2)
            .and_then(|bytes| self.usage.payload_and_metrics.checked_add(bytes))
            .is_some_and(|bytes| bytes <= self.limits.payload_and_metrics)
            && bytes <= self.remaining_read_work()
    }

    pub fn remaining_read_work(&self) -> usize {
        self.limits.read_work.saturating_sub(self.usage.read_work)
    }

    /// A successful partial read already happened. Keep its charge even when
    /// an excess sentinel, later I/O error, or font validation rejects the source.
    pub fn record_read(&mut self, bytes: usize) -> Result<(), FontLimitError> {
        self.usage.read_work = self
            .usage
            .read_work
            .checked_add(bytes)
            .unwrap_or(usize::MAX);
        if self.usage.read_work > self.limits.read_work {
            return Err(FontLimitError::ReadWork);
        }
        Ok(())
    }

    /// Even one accepted face needs its source blob and one complete metrics
    /// copy. A growing input must remain within that minimum forecast too.
    pub fn payload_read_limit(&self, maximum: u64) -> u64 {
        ((self
            .limits
            .payload_and_metrics
            .saturating_sub(self.usage.payload_and_metrics)
            / 2) as u64)
            .min(self.remaining_read_work() as u64)
            .min(maximum)
    }

    #[cfg(test)]
    pub fn usage(&self) -> FontUsage {
        self.usage
    }
}

/// The extra byte distinguishes an exact boundary from a growing/oversized file.
pub(super) fn read_font_payload(
    reader: impl Read,
    maximum: u64,
    budget: &mut FontBudget,
) -> anyhow::Result<Vec<u8>> {
    if budget.remaining_read_work() == 0 {
        return Err(FontLimitError::ReadWork.into());
    }
    let maximum = budget.payload_read_limit(maximum);
    if maximum == 0 {
        return Err(FontLimitError::Payload.into());
    }
    let mut reader = reader.take(maximum.checked_add(1).ok_or(FontLimitError::Payload)?);
    let mut bytes = Vec::new();
    let mut fragment = [0; 8192];
    loop {
        let read = reader.read(&mut fragment)?;
        if read == 0 {
            break;
        }
        budget.record_read(read)?;
        if bytes
            .len()
            .checked_add(read)
            .is_none_or(|length| length as u64 > maximum)
        {
            return Err(FontLimitError::Payload.into());
        }
        bytes.extend_from_slice(&fragment[..read]);
    }
    Ok(bytes)
}

pub(super) fn font_inventory(directory: &Path, limits: FontLimits) -> anyhow::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let mut bytes = 0usize;
    let prefix_bytes = directory.as_os_str().as_encoded_bytes().len();
    for entry in fs::read_dir(directory)? {
        // Admit before allocating the next owned path or appending it.
        if paths.len() >= limits.inventory_entries {
            return Err(FontLimitError::Inventory.into());
        }
        let entry = entry?;
        let name = entry.file_name();
        let path_bytes = prefix_bytes
            .checked_add(1)
            .and_then(|bytes| bytes.checked_add(name.as_encoded_bytes().len()))
            .ok_or(FontLimitError::Inventory)?;
        bytes = bytes
            .checked_add(path_bytes)
            .filter(|bytes| *bytes <= limits.inventory_path_bytes)
            .ok_or(FontLimitError::Inventory)?;
        paths.push(entry.path());
    }
    paths.sort();
    Ok(paths)
}

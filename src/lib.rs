#[cfg(feature = "slint-ui")]
pub mod app;
pub mod article;
pub mod book_assets;
pub mod cache;
pub mod demo;
pub mod diagnostics;
pub mod domain;
mod download_diagnostics;
#[cfg(feature = "eink-native")]
pub mod eink_ui;
pub mod glyph_cache;
pub mod hot_pages;
pub mod i18n;
#[path = "import.rs"]
pub mod importer;
pub mod input;
pub mod jobs;
#[cfg(feature = "slint-ui")]
pub mod platform;
pub mod preferences;
pub mod reader;
pub mod session;
pub mod source;
pub mod statistics;
pub mod store;

#[cfg(feature = "slint-ui")]
pub use weread_ui as ui;

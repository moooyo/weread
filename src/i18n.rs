use std::{collections::HashMap, sync::OnceLock};

use kindle_app_shell::ShellStrings;
use kindle_reader_kit::ReaderStrings;

fn table() -> &'static HashMap<&'static str, String> {
    static STRINGS: OnceLock<HashMap<&'static str, String>> = OnceLock::new();
    STRINGS.get_or_init(|| {
        let raw = std::str::from_utf8(kindle_fonts::startup_hot_bytes!(
            "../assets/i18n/zh-CN.json"
        ))
        .expect("Built-in interface translations are valid UTF-8");
        serde_json::from_str(raw).expect("Built-in interface translations")
    })
}

/// Zero-copy lookup returning a borrowed string slice from the static i18n table.
#[inline]
pub fn text_ref<'a>(key: &'a str) -> &'a str {
    table().get(key).map_or(key, String::as_str)
}

pub fn text(key: &str) -> String {
    text_ref(key).to_owned()
}

pub fn format(key: &str, values: &[(&str, String)]) -> String {
    values.iter().fold(text(key), |value, (name, replacement)| {
        value.replace(&format!("{{{name}}}"), replacement)
    })
}

pub fn shell_strings() -> &'static ShellStrings {
    static SHELL: OnceLock<ShellStrings> = OnceLock::new();
    SHELL.get_or_init(|| {
        let map = table();
        ShellStrings::from_lookup(|k| map.get(k).cloned())
            .expect("assets/i18n/zh-CN.json must cover all required suite.* ShellStrings keys")
    })
}

pub fn reader_strings() -> &'static ReaderStrings {
    static READER: OnceLock<ReaderStrings> = OnceLock::new();
    READER.get_or_init(|| {
        let map = table();
        ReaderStrings::from_lookup(|k| map.get(k).cloned())
            .expect("assets/i18n/zh-CN.json must cover all required suite.* ReaderStrings keys")
    })
}

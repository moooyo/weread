use std::{collections::BTreeMap, sync::OnceLock};

use kindle_app_shell::ShellStrings;
use kindle_reader_kit::ReaderStrings;

fn table() -> &'static BTreeMap<String, String> {
    static STRINGS: OnceLock<BTreeMap<String, String>> = OnceLock::new();
    STRINGS.get_or_init(|| {
        let raw = std::str::from_utf8(kindle_fonts::startup_hot_bytes!(
            "../assets/i18n/zh-CN.json"
        ))
        .expect("Built-in interface translations are valid UTF-8");
        serde_json::from_str(raw).expect("Built-in interface translations")
    })
}

pub fn text(key: &str) -> String {
    table()
        .get(key)
        .cloned()
        .unwrap_or_else(|| key.to_owned())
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

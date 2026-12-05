use std::{collections::BTreeMap, sync::OnceLock};

#[cfg_attr(target_os = "linux", unsafe(link_section = ".rodata.startup_hot"))]
static ZH_CN_JSON_BYTES: [u8; include_bytes!("../assets/i18n/zh-CN.json").len()] =
    *include_bytes!("../assets/i18n/zh-CN.json");

pub fn text(key: &str) -> String {
    static STRINGS: OnceLock<BTreeMap<String, String>> = OnceLock::new();
    STRINGS
        .get_or_init(|| {
            let raw = std::str::from_utf8(&ZH_CN_JSON_BYTES)
                .expect("Built-in interface translations are valid UTF-8");
            serde_json::from_str(raw).expect("Built-in interface translations")
        })
        .get(key)
        .cloned()
        .unwrap_or_else(|| key.to_owned())
}

pub fn format(key: &str, values: &[(&str, String)]) -> String {
    values.iter().fold(text(key), |value, (name, replacement)| {
        value.replace(&format!("{{{name}}}"), replacement)
    })
}

use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
};

fn emit_slint_rerun_hints(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            emit_slint_rerun_hints(&path);
        } else if path.extension().is_some_and(|ext| ext == "slint") {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}

fn write_if_changed(path: &Path, content: &[u8]) {
    if fs::read(path).ok().as_deref() == Some(content) {
        return;
    }
    fs::write(path, content).expect("Write generated UI artifact");
}

/// Strip compiler-generated `sp::BitmapFont` fallback blobs (e.g. host DejaVu Sans
/// emitted by `EmbedForSoftwareRenderer`) and their `register_bitmap_font` calls
/// from `OUT_DIR/app.rs`, while preserving all pre-rasterized `sp::StaticTextures`
/// SVG icon resources.
fn strip_unused_bitmap_fonts(app_rs: &Path) {
    let source = fs::read_to_string(app_rs).expect("Read generated Slint app.rs");
    let mut stripped_names = Vec::new();
    let mut out = String::with_capacity(source.len());
    let bytes = source.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let line_end = source[i..]
            .find('\n')
            .map_or(bytes.len(), |offset| i + offset);
        let header = &source[i..line_end];
        let trimmed = header.trim_start();
        if trimmed.starts_with("static SLINT_EMBEDDED_RESOURCE_")
            && trimmed.contains("BitmapFont")
        {
            let leading = header.len() - trimmed.len();
            let name_start = i + leading + "static ".len();
            let name_end = source[name_start..]
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .map_or(line_end, |offset| name_start + offset);
            stripped_names.push(source[name_start..name_end].to_owned());

            // Skip balanced `{ ... }` block through trailing `;`, respecting Rust
            // string and char literals (e.g. `code_point : '{'` or `'}'`).
            let mut j = i;
            let mut depth = 0usize;
            let mut seen_brace = false;
            while j < bytes.len() {
                let b = bytes[j];
                if b == b'"' {
                    j += 1;
                    while j < bytes.len() {
                        if bytes[j] == b'\\' {
                            j += 2;
                            continue;
                        }
                        if bytes[j] == b'"' {
                            j += 1;
                            break;
                        }
                        j += 1;
                    }
                    continue;
                }
                if b == b'\'' {
                    if j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                        j += 2;
                        while j < bytes.len() && bytes[j] != b'\'' {
                            j += 1;
                        }
                        if j < bytes.len() {
                            j += 1;
                        }
                        continue;
                    } else if j + 2 < bytes.len() && bytes[j + 2] == b'\'' {
                        j += 3;
                        continue;
                    } else if j + 1 < bytes.len() {
                        if let Some(ch) = source[j + 1..].chars().next() {
                            let next_pos = j + 1 + ch.len_utf8();
                            if next_pos < bytes.len() && bytes[next_pos] == b'\'' {
                                j = next_pos + 1;
                                continue;
                            }
                        }
                    }
                }
                if b == b'{' {
                    depth += 1;
                    seen_brace = true;
                } else if b == b'}' {
                    depth = depth.saturating_sub(1);
                } else if b == b';' && seen_brace && depth == 0 {
                    j += 1;
                    break;
                }
                j += 1;
            }
            i = j;
            continue;
        }
        let next_nl = if line_end < bytes.len() {
            line_end + 1
        } else {
            bytes.len()
        };
        out.push_str(&source[i..next_nl]);
        i = next_nl;
    }

    if stripped_names.is_empty() {
        return;
    }

    let mut filtered = String::with_capacity(out.len());
    for line in out.split_inclusive('\n') {
        if line.contains("register_bitmap_font")
            && stripped_names.iter().any(|name| line.contains(name.as_str()))
        {
            continue;
        }
        filtered.push_str(line);
    }
    fs::write(app_rs, filtered).expect("Write stripped Slint app.rs");
}

fn main() {
    let manifest_dir =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));
    let ui_dir = manifest_dir.parent().expect("ui/ directory");
    let repo_root = ui_dir.parent().expect("repository root");

    let i18n_path = repo_root.join("assets/i18n/zh-CN.json");
    let design_tokens_path = repo_root.join("assets/design-tokens.json");
    let ui_kit = repo_root.join("third_party/kindle-dev-kit/ui");

    println!("cargo:rerun-if-changed={}", i18n_path.display());
    println!("cargo:rerun-if-changed={}", design_tokens_path.display());
    emit_slint_rerun_hints(ui_dir);
    emit_slint_rerun_hints(&ui_kit);

    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    let labels: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(
        &fs::read(&i18n_path).expect("Read interface translations"),
    )
    .expect("Parse interface translations");
    let mut translations = String::from("export global Strings {\n");
    for (key, value) in labels {
        let value = serde_json::to_string(value.as_str().expect("Translation must be text"))
            .expect("Escape translation");
        translations.push_str(&format!(
            "    out property <string> {}: {};\n",
            key.replace('_', "-"),
            value
        ));
    }
    translations.push_str("}\n");
    write_if_changed(&output.join("strings.slint"), translations.as_bytes());

    let scale_factor = if env::var_os("CARGO_FEATURE_KINDLE").is_some() {
        2.0
    } else {
        1.0
    };
    let configuration = slint_build::CompilerConfiguration::new()
        .with_include_paths(vec![output.clone()])
        .with_library_paths(HashMap::from([("kindle-ui".into(), ui_kit)]))
        .with_style("fluent".into())
        .embed_resources(slint_build::EmbedResourcesKind::EmbedForSoftwareRenderer)
        .with_scale_factor(scale_factor);
    slint_build::compile_with_config(ui_dir.join("app.slint"), configuration)
        .expect("Compile the application interface");
    strip_unused_bitmap_fonts(&output.join("app.rs"));
}

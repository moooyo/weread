use std::{
    collections::HashMap,
    env,
    fmt::Write,
    fs,
    io::Read,
    path::{Path, PathBuf},
};

#[cfg(feature = "bundled-font-preflight")]
#[allow(dead_code)]
#[path = "src/main_font_budget.rs"]
mod font_budget;

const BUNDLED_FONT_FILES: &[(&str, &str)] = &[
    ("SANS_REGULAR", "NotoSansSC-Regular.otf"),
    ("SANS_MEDIUM", "NotoSansSC-Medium.otf"),
    ("SANS_BOLD", "NotoSansSC-Bold.otf"),
    ("SERIF_LIGHT", "NotoSerifSC-Light.otf"),
    ("SERIF_REGULAR", "NotoSerifSC-Regular.otf"),
    ("SERIF_MEDIUM", "NotoSerifSC-Medium.otf"),
    ("SERIF_BOLD", "NotoSerifSC-Bold.otf"),
];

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

fn prepare_bundled_fonts(output: &Path) {
    let directory = output.join("fonts");
    fs::create_dir_all(&directory).expect("Create generated font directory");
    let mut declarations = String::new();
    println!("cargo:rerun-if-changed=assets/fonts/manifest.json");
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read("assets/fonts/manifest.json").expect("Read the bundled font manifest"),
    )
    .expect("Parse the bundled font manifest");
    let mut startup_digests = Vec::new();
    for file in [
        "NotoSansSC-Regular.otf",
        "NotoSansSC-Bold.otf",
        "NotoSerifSC-Bold.otf",
    ] {
        let entry = manifest["fonts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|font| font["decompressed_file"] == file)
            .expect("Missing startup bundled font manifest entry");
        startup_digests.push(
            entry["decompressed_sha256"]
                .as_str()
                .expect("Missing decompressed_sha256"),
        );
    }
    writeln!(
        declarations,
        "const BUNDLED_STARTUP_FONT_DIGESTS: &str = \"{}:otf-repack-v1\";",
        startup_digests.join(":")
    )
    .unwrap();
    #[cfg(feature = "bundled-font-preflight")]
    let mut preflight_budget = {
        println!("cargo:rerun-if-changed=src/main_font_budget.rs");
        font_budget::FontBudget::default()
    };
    for &(symbol, name) in BUNDLED_FONT_FILES {
        let source = format!("assets/fonts/{name}.gz");
        println!("cargo:rerun-if-changed={source}");
        let compressed = fs::File::open(&source).expect("Read a bundled font source");
        let mut raw_bytes = Vec::new();
        flate2::read::GzDecoder::new(compressed)
            .take(64 * 1024 * 1024 + 1)
            .read_to_end(&mut raw_bytes)
            .expect("Expand a bundled font at build time");
        assert!(
            raw_bytes.len() <= 64 * 1024 * 1024,
            "Bundled font exceeds the size limit"
        );
        #[cfg(feature = "bundled-font-preflight")]
        {
            use sha2::{Digest, Sha256};
            let entry = manifest["fonts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|font| font["decompressed_file"] == name)
                .expect("Missing bundled font manifest entry");
            assert_eq!(
                format!("{:x}", Sha256::digest(&raw_bytes)),
                entry["decompressed_sha256"].as_str().unwrap(),
                "Unreviewed bundled font {name}"
            );
            assert!(
                !raw_bytes.starts_with(b"ttcf"),
                "Expected a standalone bundled CFF font: {name}"
            );
        }
        let bytes = kindle_fonts::otf::repack_otf_for_fast_startup(&raw_bytes)
            .expect("Repack bundled OTF font for fast startup");
        let target = directory.join(name);
        if fs::read(&target).ok().as_deref() != Some(bytes.as_slice()) {
            fs::write(&target, &bytes).expect("Write a generated font payload");
        }
        // A named array has one storage identity even through const tables in
        // other codegen units; a promoted include_bytes! slice need not.
        // Place deferred bundled weights in `.rodata.cold_deferred` on Linux so
        // cold-start mmap readahead stays isolated from unused font payloads.
        let cold_deferred = matches!(
            symbol,
            "SANS_MEDIUM" | "SERIF_LIGHT" | "SERIF_REGULAR" | "SERIF_MEDIUM"
        );
        if cold_deferred {
            writeln!(
                declarations,
                "#[cfg_attr(target_os = \"linux\", unsafe(link_section = \".cold_deferred_rodata\"))]"
            )
            .unwrap();
        }
        writeln!(declarations, "static {symbol}_BYTES: [u8; {}] = *include_bytes!(concat!(env!(\"OUT_DIR\"), \"/fonts/{name}\"));\nconst {symbol}: &[u8] = &{symbol}_BYTES;", bytes.len()).unwrap();
        #[cfg(feature = "bundled-font-preflight")]
        {
            println!("cargo:rerun-if-changed={}", target.display());
            preflight_budget
                .record_read(bytes.len())
                .unwrap_or_else(|e| panic!("Bundled font read budget failed for {name}: {e}"));
            preflight_budget
                .reserve_font(bytes.len(), 1)
                .unwrap_or_else(|e| panic!("Bundled font reserve failed for {name}: {e}"));
            let face = owned_ttf_parser::Face::parse(&bytes, 0)
                .unwrap_or_else(|e| panic!("Bundled font parse failed for {name}: {e}"));
            assert!(
                !face.is_variable(),
                "Expected a static bundled font without variation axes: {name}"
            );
            let raw = owned_ttf_parser::RawFace::parse(&bytes, 0)
                .unwrap_or_else(|e| panic!("Bundled font directory parse failed for {name}: {e}"));
            assert!(
                raw.table_records
                    .into_iter()
                    .any(|record| record.tag == owned_ttf_parser::Tag::from_bytes(b"CFF ")),
                "Expected a CFF1 font in the bundled manifest: {name}"
            );
        }
    }
    let generated = output.join("bundled_fonts.rs");
    if fs::read(&generated).ok().as_deref() != Some(declarations.as_bytes()) {
        fs::write(&generated, declarations).expect("Write bundled font declarations");
    }
    #[cfg(feature = "bundled-font-preflight")]
    println!("cargo:rerun-if-changed={}", generated.display());
}

fn main() {
    println!("cargo:rerun-if-changed=assets/i18n/zh-CN.json");
    println!("cargo:rerun-if-changed=assets/design-tokens.json");
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    prepare_bundled_fonts(&output);
    let labels: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(
        &fs::read("assets/i18n/zh-CN.json").expect("Read interface translations"),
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
    fs::write(output.join("strings.slint"), translations).expect("Write generated translations");
    let scale_factor = if env::var_os("CARGO_FEATURE_KINDLE").is_some() {
        2.0
    } else {
        1.0
    };
    let ui_kit = PathBuf::from("third_party/kindle-dev-kit/ui");
    let configuration = slint_build::CompilerConfiguration::new()
        .with_include_paths(vec![output.clone()])
        .with_library_paths(HashMap::from([("kindle-ui".into(), ui_kit)]))
        .with_style("fluent".into())
        .embed_resources(slint_build::EmbedResourcesKind::EmbedForSoftwareRenderer)
        .with_scale_factor(scale_factor);
    slint_build::compile_with_config("ui/app.slint", configuration)
        .expect("Compile the application interface");
    strip_unused_bitmap_fonts(&output.join("app.rs"));
}

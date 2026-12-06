use std::{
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
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    prepare_bundled_fonts(&output);
}

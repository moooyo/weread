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

const STARTUP_FONT_FILES: &[(&str, &str)] = &[
    ("STARTUP_SANS_REGULAR", "StartupSansSC-Regular.otf"),
    ("STARTUP_SANS_BOLD", "StartupSansSC-Bold.otf"),
];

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
    println!("cargo:rerun-if-changed=assets/fonts/startup_manifest.json");
    #[cfg(feature = "bundled-font-preflight")]
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read("assets/fonts/manifest.json").expect("Read the bundled font manifest"),
    )
    .expect("Parse the bundled font manifest");
    let startup_manifest: serde_json::Value = serde_json::from_slice(
        &fs::read("assets/fonts/startup_manifest.json")
            .expect("Read the startup bundled font manifest"),
    )
    .expect("Parse the startup bundled font manifest");
    let mut startup_digests = Vec::new();
    for file in [
        "StartupSansSC-Regular.otf.gz",
        "StartupSansSC-Bold.otf.gz",
    ] {
        let entry = startup_manifest["faces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|font| font["file"] == file)
            .expect("Missing startup bundled font manifest entry");
        startup_digests.push(
            entry["uncompressed_sha256"]
                .as_str()
                .expect("Missing uncompressed_sha256"),
        );
    }
    writeln!(
        declarations,
        "const BUNDLED_STARTUP_FONT_DIGESTS: &str = \"{}:startup-subset-v1\";",
        startup_digests.join(":")
    )
    .unwrap();
    #[cfg(feature = "bundled-font-preflight")]
    let mut preflight_budget = {
        println!("cargo:rerun-if-changed=src/main_font_budget.rs");
        font_budget::FontBudget::default()
    };
    for &(symbol, name) in STARTUP_FONT_FILES {
        let source = format!("assets/fonts/{name}.gz");
        println!("cargo:rerun-if-changed={source}");
        let compressed = fs::File::open(&source).expect("Read a startup bundled font source");
        let mut raw_bytes = Vec::new();
        flate2::read::GzDecoder::new(compressed)
            .take(64 * 1024 * 1024 + 1)
            .read_to_end(&mut raw_bytes)
            .expect("Expand a startup bundled font at build time");
        assert!(
            raw_bytes.len() <= 64 * 1024 * 1024,
            "Startup bundled font exceeds the size limit"
        );
        #[cfg(feature = "bundled-font-preflight")]
        {
            use sha2::{Digest, Sha256};
            let gz_name = format!("{name}.gz");
            let entry = startup_manifest["faces"]
                .as_array()
                .unwrap()
                .iter()
                .find(|font| font["file"] == gz_name)
                .expect("Missing startup bundled font manifest entry");
            assert_eq!(
                format!("{:x}", Sha256::digest(&raw_bytes)),
                entry["uncompressed_sha256"].as_str().unwrap(),
                "Unreviewed startup bundled font {name}"
            );
            assert!(
                !raw_bytes.starts_with(b"ttcf"),
                "Expected a standalone startup CFF font: {name}"
            );
        }
        let bytes = kindle_fonts::otf::repack_otf_for_fast_startup(&raw_bytes)
            .expect("Repack startup bundled OTF font for fast startup");
        let target = directory.join(name);
        kindle_fonts::build_support::write_if_changed(&target, &bytes)
            .expect("Write a generated startup font payload");
        writeln!(
            declarations,
            "#[cfg_attr(target_os = \"linux\", unsafe(link_section = \".rodata.startup_hot\"))]"
        )
        .unwrap();
        writeln!(
            declarations,
            "static {symbol}_BYTES: [u8; {}] = *include_bytes!(concat!(env!(\"OUT_DIR\"), \"/fonts/{name}\"));\nconst {symbol}: &[u8] = &{symbol}_BYTES;",
            bytes.len()
        )
        .unwrap();
        #[cfg(feature = "bundled-font-preflight")]
        {
            println!("cargo:rerun-if-changed={}", target.display());
            preflight_budget
                .record_read(bytes.len())
                .unwrap_or_else(|e| panic!("Startup font read budget failed for {name}: {e}"));
            preflight_budget
                .reserve_font(bytes.len(), 1)
                .unwrap_or_else(|e| panic!("Startup font reserve failed for {name}: {e}"));
            let face = owned_ttf_parser::Face::parse(&bytes, 0)
                .unwrap_or_else(|e| panic!("Startup font parse failed for {name}: {e}"));
            assert!(
                !face.is_variable(),
                "Expected a static startup font without variation axes: {name}"
            );
            let raw = owned_ttf_parser::RawFace::parse(&bytes, 0)
                .unwrap_or_else(|e| panic!("Startup font directory parse failed for {name}: {e}"));
            assert!(
                raw.table_records
                    .into_iter()
                    .any(|record| record.tag == owned_ttf_parser::Tag::from_bytes(b"CFF ")),
                "Expected a CFF1 font in the startup manifest: {name}"
            );
        }
    }
    if env::var_os("CARGO_FEATURE_SLINT_UI").is_some() {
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
            kindle_fonts::build_support::write_if_changed(&target, &bytes)
                .expect("Write a generated font payload");
            // A named array has one storage identity even through const tables in
            // other codegen units; a promoted include_bytes! slice need not.
            // Place all full bundled weights in `.rodata.cold_deferred` on Linux so
            // cold-start mmap readahead only touches `.rodata.startup_hot` subsets.
            writeln!(
                declarations,
                "#[cfg_attr(target_os = \"linux\", unsafe(link_section = \".rodata.cold_deferred\"))]"
            )
            .unwrap();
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
    }
    let generated = output.join("bundled_fonts.rs");
    kindle_fonts::build_support::write_if_changed(&generated, declarations.as_bytes())
        .expect("Write bundled font declarations");
    #[cfg(feature = "bundled-font-preflight")]
    println!("cargo:rerun-if-changed={}", generated.display());
}

fn main() {
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    prepare_bundled_fonts(&output);
}

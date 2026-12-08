use std::{
    env, fs,
    io::Read,
    path::{Path, PathBuf},
};

const STARTUP_FONT_NAME: &str = "StartupSansSC-Regular.otf";
const MAX_FONT_BYTES: usize = 64 * 1024 * 1024;

fn prepare_startup_font(output: &Path) {
    let source = format!("assets/fonts/{STARTUP_FONT_NAME}.gz");
    println!("cargo:rerun-if-changed={source}");
    let compressed = fs::File::open(&source).expect("Read startup bundled font source");
    let mut raw_bytes = Vec::new();
    flate2::read::GzDecoder::new(compressed)
        .take((MAX_FONT_BYTES + 1) as u64)
        .read_to_end(&mut raw_bytes)
        .expect("Expand startup bundled font at build time");
    assert!(
        raw_bytes.len() <= MAX_FONT_BYTES,
        "Startup bundled font exceeds size limit"
    );
    let bytes = kindle_fonts::otf::repack_otf_for_fast_startup(&raw_bytes)
        .expect("Repack startup bundled OTF font for fast startup");
    let directory = output.join("fonts");
    fs::create_dir_all(&directory).expect("Create generated font directory");
    let target = directory.join(STARTUP_FONT_NAME);
    kindle_fonts::build_support::write_if_changed(&target, &bytes)
        .expect("Write generated startup font payload");
}

fn main() {
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    prepare_startup_font(&output);
}

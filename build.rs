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
#[cfg(feature = "bundled-font-preflight")]
#[allow(dead_code)]
#[path = "src/main_glyph_budget.rs"]
mod glyph_budget;
#[cfg(feature = "bundled-font-preflight")]
#[path = "src/main_glyph_cff.rs"]
mod glyph_cff;

const BUNDLED_FONT_FILES: &[(&str, &str)] = &[
    ("SANS_REGULAR", "NotoSansSC-Regular.otf"),
    ("SANS_MEDIUM", "NotoSansSC-Medium.otf"),
    ("SANS_BOLD", "NotoSansSC-Bold.otf"),
    ("SERIF_LIGHT", "NotoSerifSC-Light.otf"),
    ("SERIF_REGULAR", "NotoSerifSC-Regular.otf"),
    ("SERIF_MEDIUM", "NotoSerifSC-Medium.otf"),
    ("SERIF_BOLD", "NotoSerifSC-Bold.otf"),
];

fn sfnt_table_checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    let mut chunks = data.chunks_exact(4);
    for chunk in &mut chunks {
        sum = sum.wrapping_add(u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut tail = [0u8; 4];
        tail[..rem.len()].copy_from_slice(rem);
        sum = sum.wrapping_add(u32::from_be_bytes(tail));
    }
    sum
}

/// Repack a standalone OpenType CFF font so all horizontal metadata and metrics
/// tables sit contiguously at the front of the file, `CFF ` sits last, and
/// unused vertical-writing tables (`vhea`, `vmtx`, `VORG`) are dropped.
/// This eliminates Linux 128 KB mmap readahead collateral into `CFF ` and `vmtx`
/// during cold startup while keeping every retained table byte-for-byte identical.
fn repack_otf_for_fast_startup(raw: &[u8]) -> Vec<u8> {
    assert!(raw.len() >= 12, "Bundled font header is truncated");
    let sfnt_version = &raw[0..4];
    assert_eq!(sfnt_version, b"OTTO", "Expected standalone CFF OpenType font");
    let num_tables = u16::from_be_bytes([raw[4], raw[5]]) as usize;
    assert!(
        raw.len() >= 12 + num_tables * 16,
        "Bundled font table directory is truncated"
    );

    struct Table<'a> {
        tag: [u8; 4],
        data: &'a [u8],
    }

    let mut tables = Vec::with_capacity(num_tables);
    for index in 0..num_tables {
        let rec = 12 + index * 16;
        let tag: [u8; 4] = raw[rec..rec + 4].try_into().unwrap();
        if matches!(&tag, b"vhea" | b"vmtx" | b"VORG") {
            continue;
        }
        let offset = u32::from_be_bytes(raw[rec + 8..rec + 12].try_into().unwrap()) as usize;
        let length = u32::from_be_bytes(raw[rec + 12..rec + 16].try_into().unwrap()) as usize;
        let end = offset.checked_add(length).expect("Font table bounds overflow");
        assert!(end <= raw.len(), "Font table exceeds file bounds");
        tables.push(Table {
            tag,
            data: &raw[offset..end],
        });
    }

    // Physical payload order: all horizontal metadata/metrics contiguously first,
    // giant `CFF ` glyph outline table last.
    fn physical_rank(tag: &[u8; 4]) -> u8 {
        match tag {
            b"head" => 0,
            b"hhea" => 1,
            b"maxp" => 2,
            b"OS/2" => 3,
            b"name" => 4,
            b"cmap" => 5,
            b"post" => 6,
            b"GDEF" => 7,
            b"GPOS" => 8,
            b"GSUB" => 9,
            b"hmtx" => 10,
            b"CFF " => 255,
            _ => 50,
        }
    }
    tables.sort_by_key(|t| (physical_rank(&t.tag), t.tag));

    let kept_count = tables.len() as u16;
    let header_len = 12 + tables.len() * 16;
    let total_len: usize = header_len
        + tables
            .iter()
            .map(|t| (t.data.len() + 3) & !3)
            .sum::<usize>();
    let mut out = vec![0u8; total_len];

    // Write SFNT offset table.
    let highest_pow2_exp = (15 - kept_count.leading_zeros()) as u16;
    let search_range = (1u16 << highest_pow2_exp) * 16;
    let range_shift = kept_count * 16 - search_range;
    out[0..4].copy_from_slice(sfnt_version);
    out[4..6].copy_from_slice(&kept_count.to_be_bytes());
    out[6..8].copy_from_slice(&search_range.to_be_bytes());
    out[8..10].copy_from_slice(&highest_pow2_exp.to_be_bytes());
    out[10..12].copy_from_slice(&range_shift.to_be_bytes());

    let mut dir_entries: Vec<([u8; 4], u32, u32, u32)> = Vec::with_capacity(tables.len());
    let mut cursor = header_len;
    let mut head_offset = None;
    for table in &tables {
        let start = cursor;
        out[start..start + table.data.len()].copy_from_slice(table.data);
        if &table.tag == b"head" {
            assert!(table.data.len() >= 12, "Truncated head table");
            out[start + 8..start + 12].fill(0);
            head_offset = Some(start);
        }
        let checksum = sfnt_table_checksum(&out[start..start + table.data.len()]);
        dir_entries.push((table.tag, checksum, start as u32, table.data.len() as u32));
        cursor += (table.data.len() + 3) & !3;
    }
    assert_eq!(cursor, total_len);

    // OpenType requires the table directory records to be sorted ascending by tag.
    dir_entries.sort_by_key(|entry| entry.0);
    for (index, (tag, checksum, offset, length)) in dir_entries.into_iter().enumerate() {
        let rec = 12 + index * 16;
        out[rec..rec + 4].copy_from_slice(&tag);
        out[rec + 4..rec + 8].copy_from_slice(&checksum.to_be_bytes());
        out[rec + 8..rec + 12].copy_from_slice(&offset.to_be_bytes());
        out[rec + 12..rec + 16].copy_from_slice(&length.to_be_bytes());
    }

    let head_start = head_offset.expect("Missing head table in bundled font");
    let adjustment = 0xB1B0_AFBA_u32.wrapping_sub(sfnt_table_checksum(&out));
    out[head_start + 8..head_start + 12].copy_from_slice(&adjustment.to_be_bytes());
    out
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
    let (mut charges, mut preflight_budget) = {
        for path in [
            "src/main_font_budget.rs",
            "src/main_glyph_budget.rs",
            "src/main_glyph_cff.rs",
        ] {
            println!("cargo:rerun-if-changed={path}");
        }
        (String::new(), font_budget::FontBudget::default())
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
        let bytes = repack_otf_for_fast_startup(&raw_bytes);
        let target = directory.join(name);
        if fs::read(&target).ok().as_deref() != Some(bytes.as_slice()) {
            fs::write(&target, &bytes).expect("Write a generated font payload");
        }
        // A named array has one storage identity even through const tables in
        // other codegen units; a promoted include_bytes! slice need not.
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
            let charge = glyph_budget::admit_font_glyphs_with_cff(
                &bytes,
                0,
                &mut preflight_budget,
                None,
            )
            .unwrap_or_else(|e| panic!("Bundled glyph preflight failed for {name}: {e}"))
            .expect("Expected a CFF1 font in the bundled manifest");
            writeln!(charges, "    ({symbol}, font_budget::CffLoopCharge {{ work: {}, visits: {}, points: {}, memory: {} }}),", charge.work, charge.visits, charge.points, charge.memory).unwrap();
        }
    }
    #[cfg(feature = "bundled-font-preflight")]
    write!(
        declarations,
        "#[cfg(test)]\nstatic BUNDLED_CFF_RECEIPTS: &[(&[u8], font_budget::CffLoopCharge)] = &[\n{charges}];\n"
    )
    .unwrap();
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
    let configuration = slint_build::CompilerConfiguration::new()
        .with_include_paths(vec![output.clone()])
        .with_style("fluent".into())
        .embed_resources(slint_build::EmbedResourcesKind::EmbedForSoftwareRenderer)
        .with_scale_factor(scale_factor);
    slint_build::compile_with_config("ui/app.slint", configuration)
        .expect("Compile the application interface");
    strip_unused_bitmap_fonts(&output.join("app.rs"));
}

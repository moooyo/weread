use super::*;

const STARTUP_FONTS: &[(&str, &[u8])] = &[
    ("StartupSansSC-Regular.otf.gz", STARTUP_SANS_REGULAR),
    ("StartupSansSC-Bold.otf.gz", STARTUP_SANS_BOLD),
];

const FONTS: &[(&str, &[u8])] = &[
    ("NotoSansSC-Regular.otf", SANS_REGULAR),
    ("NotoSansSC-Medium.otf", SANS_MEDIUM),
    ("NotoSansSC-Bold.otf", SANS_BOLD),
    ("NotoSerifSC-Light.otf", SERIF_LIGHT),
    ("NotoSerifSC-Regular.otf", SERIF_REGULAR),
    ("NotoSerifSC-Medium.otf", SERIF_MEDIUM),
    ("NotoSerifSC-Bold.otf", SERIF_BOLD),
];

#[test]
fn expanded_fonts_match_the_accepted_font_manifest() {
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;
    use std::io::Read;

    fn parse_sfnt_tables(data: &[u8]) -> BTreeMap<[u8; 4], (usize, &[u8])> {
        let count = u16::from_be_bytes([data[4], data[5]]) as usize;
        let mut tables = BTreeMap::new();
        for index in 0..count {
            let rec = 12 + index * 16;
            let tag: [u8; 4] = data[rec..rec + 4].try_into().unwrap();
            let offset = u32::from_be_bytes(data[rec + 8..rec + 12].try_into().unwrap()) as usize;
            let length = u32::from_be_bytes(data[rec + 12..rec + 16].try_into().unwrap()) as usize;
            tables.insert(tag, (offset, &data[offset..offset + length]));
        }
        tables
    }

    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../assets/fonts/manifest.json")).unwrap();
    let entries = manifest["fonts"].as_array().unwrap();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for (name, bytes) in FONTS {
        let entry = entries
            .iter()
            .find(|entry| entry["decompressed_file"] == *name)
            .unwrap();
        let compressed = std::fs::File::open(root.join(format!("assets/fonts/{name}.gz"))).unwrap();
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(compressed)
            .read_to_end(&mut raw)
            .unwrap();
        assert_eq!(
            raw.len() as u64,
            entry["decompressed_bytes"].as_u64().unwrap()
        );
        assert_eq!(
            hex::encode(Sha256::digest(&raw)),
            entry["decompressed_sha256"].as_str().unwrap()
        );

        let raw_tables = parse_sfnt_tables(&raw);
        let repacked_tables = parse_sfnt_tables(bytes);
        for dropped in [b"vhea", b"vmtx", b"VORG"] {
            assert!(
                !repacked_tables.contains_key(dropped),
                "{name} still contains unused vertical table {:?}",
                std::str::from_utf8(dropped)
            );
        }
        let mut max_non_cff_end = 0usize;
        for (tag, (_, raw_slice)) in &raw_tables {
            if matches!(tag, b"vhea" | b"vmtx" | b"VORG") {
                continue;
            }
            let &(repacked_off, repacked_slice) = repacked_tables
                .get(tag)
                .unwrap_or_else(|| panic!("{name} missing retained table {:?}", tag));
            if tag == b"head" {
                // `head.checkSumAdjustment` (bytes 8..12) updates when tables move.
                assert_eq!(&repacked_slice[..8], &raw_slice[..8], "{name} head prefix");
                assert_eq!(&repacked_slice[12..], &raw_slice[12..], "{name} head suffix");
            } else {
                assert_eq!(repacked_slice, *raw_slice, "{name} table {:?}", tag);
            }
            if tag != b"CFF " {
                max_non_cff_end = max_non_cff_end.max(repacked_off + repacked_slice.len());
            }
        }
        let (cff_off, _) = repacked_tables[b"CFF "];
        assert!(
            cff_off >= max_non_cff_end,
            "{name} CFF table ({cff_off}) must sit after all horizontal metadata tables ({max_non_cff_end})"
        );
    }
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry["available"] == true)
            .count(),
        FONTS.len()
    );
}

#[test]
fn prepared_bundled_font_retains_static_bytes_and_resource_admission() {
    super::font_budget_tests::initialize_font_test_platform();
    let mut budget = FontBudget::default();
    let prepared = prepare_bundled_font(SANS_REGULAR, &mut budget).unwrap();
    let bytes = prepared.bytes.as_ref().as_ref();
    assert_eq!(bytes.as_ptr(), SANS_REGULAR.as_ptr());
    assert_eq!(bytes.len(), SANS_REGULAR.len());
    assert!(!prepared.faces.is_empty());
    assert_eq!(budget.temporary_registrations, 1);
    assert_eq!(budget.shared_registrations, 0);
    assert!(prepare_bundled_font(b"invalid font", &mut FontBudget::default()).is_err());
}

#[test]
fn static_metrics_preserve_owned_font_advances_kerning_and_fallbacks() {
    for (_, bytes) in FONTS {
        let borrowed = TextMetrics::from_static_font(bytes, 0).unwrap();
        let owned = TextMetrics::from_font(bytes, 0).unwrap();
        for size in [16.0, 24.0, 36.0] {
            for text in [
                "AV To WeRead",
                "\u{4e2d}\u{6587}\u{3002}",
                "a\u{301}\t \u{10ffff}",
            ] {
                assert_eq!(borrowed.measure(text, size), owned.measure(text, size));
            }
        }
        assert_eq!(
            TextMetrics::from_static_font(bytes, 1).is_err(),
            TextMetrics::from_font(bytes, 1).is_err()
        );
    }
}

#[test]
fn startup_font_subsets_match_manifest_and_stay_compact() {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../assets/fonts/startup_manifest.json")).unwrap();
    let faces = manifest["faces"].as_array().unwrap();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    assert_eq!(faces.len(), STARTUP_FONTS.len());
    for (gz_name, bytes) in STARTUP_FONTS {
        let entry = faces
            .iter()
            .find(|face| face["file"] == *gz_name)
            .unwrap();
        let compressed = std::fs::File::open(root.join(format!("assets/fonts/{gz_name}"))).unwrap();
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(compressed)
            .read_to_end(&mut raw)
            .unwrap();
        assert_eq!(
            raw.len() as u64,
            entry["uncompressed_bytes"].as_u64().unwrap()
        );
        assert_eq!(
            hex::encode(Sha256::digest(&raw)),
            entry["uncompressed_sha256"].as_str().unwrap()
        );
        assert!(
            bytes.len() <= 512 * 1024,
            "{gz_name} startup subset exceeds 512 KiB budget: {} bytes",
            bytes.len()
        );
        let metrics = TextMetrics::from_static_font(bytes, 0).unwrap();
        assert!(metrics.measure("WeRead 书架 统计 设置", 24.0) > 0.0);
    }
}

#[test]
fn startup_font_registration_defers_secondary_serif_weights_until_completion() {
    super::font_budget_tests::initialize_font_test_platform();
    let ui = AppWindow::new().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let fonts = BundledFonts::load().unwrap();
    let (mut records, deferred, startup_blob_ids) =
        initialize_startup_fonts(&ui, fonts, directory.path().to_path_buf(), false).unwrap();
    assert_eq!(startup_blob_ids.len(), 2);
    assert_ne!(startup_blob_ids[0], startup_blob_ids[1]);
    assert_eq!(
        (
            deferred.budget.shared_registrations,
            deferred.budget.temporary_registrations,
            deferred.budget.metric_copies
        ),
        (0, 0, 0)
    );
    let song = records.iter().find(|record| record.id == "song").unwrap();
    assert!(song.weights.is_empty());
    assert_eq!(song.family, "StartupSansSC");
    assert_eq!(
        ui.global::<Theme>().get_serif_font().as_str(),
        song.family.as_str()
    );
    let hei = records.iter().find(|record| record.id == "hei").unwrap();
    assert!(hei.weights.is_empty());
    assert_eq!(hei.family, "StartupSansSC");
    assert_eq!(
        ui.global::<Theme>().get_ui_font().as_str(),
        hei.family.as_str()
    );
    deferred.complete(&mut records).unwrap();
    let song = records.iter().find(|record| record.id == "song").unwrap();
    assert_eq!(song.family, "Noto Serif CJK SC");
    assert_eq!(
        ui.global::<Theme>().get_serif_font().as_str(),
        song.family.as_str()
    );
    assert_eq!(
        song.weights.keys().copied().collect::<Vec<_>>(),
        vec![300, 400, 500, 700]
    );
    let hei = records.iter().find(|record| record.id == "hei").unwrap();
    assert_eq!(hei.family, "Noto Sans CJK SC");
    assert_eq!(
        ui.global::<Theme>().get_ui_font().as_str(),
        hei.family.as_str()
    );
    assert_eq!(
        hei.weights.keys().copied().collect::<Vec<_>>(),
        vec![400, 500, 700]
    );
    // Verify real static font metrics were installed for both Reader families.
    assert!(song.metrics.measure("中文测试", 24.0) > 0.0);
    assert!(hei.metrics.measure("中文测试", 24.0) > 0.0);
}

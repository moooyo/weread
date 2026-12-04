"""Verify startup symbol ordering classification in generate-symbol-order.py."""

import importlib.util
from pathlib import Path
import tempfile
import unittest


SCRIPT_PATH = (
    Path(__file__).resolve().parents[1] / "kindle" / "generate-symbol-order.py"
)


def load_module():
    spec = importlib.util.spec_from_file_location("generate_symbol_order", SCRIPT_PATH)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


class SymbolOrderTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.mod = load_module()

    def test_collect_hot_slint_inners_matches_suffixed_roots_and_prunes_cold_screens(self):
        sample_app_rs = """
        struct InnerAppWindow {
            library: InnerLibraryScreen_root_144,
            reader_cond: InnerComponent_201,
            library_cond: InnerComponent_202,
        }
        impl InnerAppWindow {
            fn init() {
                let _ = InnerLibraryScreen_root_144::new();
                let _ = InnerComponent_201::new();
                let _ = InnerComponent_202::new();
            }
        }
        struct InnerLibraryScreen_root_144 {
            card: InnerComponent_203,
        }
        impl InnerLibraryScreen_root_144 {
            fn init() {
                // Module path contains ReaderPrerenderWindow; must not mark hot screen cold.
                let _ = slint_generatedReaderPrerenderWindow::LibraryModel::get();
                let _ = InnerComponent_203::new();
            }
        }
        // Adjacent non-Inner cold helper must not bleed into the previous Inner block.
        pub struct SearchScreenHelper {
            _cold: InnerReaderScreen_root_88,
        }
        struct InnerComponent_203 {
            cover: InnerCoverArt_root_115,
        }
        struct InnerCoverArt_root_115 {
            _x: u32,
        }
        struct InnerComponent_202 {
            shelf: InnerLibraryScreen_root_144,
        }
        struct InnerComponent_201 {
            reader: InnerReaderScreen_root_88,
        }
        struct InnerReaderScreen_root_88 {
            _y: u32,
        }
        struct InnerReaderPrerenderWindow {
            _z: u32,
        }
        """
        with tempfile.TemporaryDirectory() as tmp:
            app_rs = Path(tmp) / "app.rs"
            app_rs.write_text(sample_app_rs, encoding="utf-8")
            hot = self.mod.collect_hot_slint_inners(app_rs)

        self.assertIn("InnerAppWindow", hot)
        self.assertIn("InnerLibraryScreen_root_144", hot)
        self.assertIn("InnerCoverArt_root_115", hot)
        self.assertIn("InnerComponent_202", hot)
        self.assertIn("InnerComponent_203", hot)
        self.assertNotIn("InnerComponent_201", hot)
        self.assertNotIn("InnerReaderScreen_root_88", hot)
        self.assertNotIn("InnerReaderPrerenderWindow", hot)

    def test_classify_slint_generated_strips_module_name_before_cold_filter(self):
        hot = {"InnerAppWindow", "InnerLibraryScreen_root_144", "InnerCoverArt_root_115"}
        classify = self.mod.classify_startup_phase

        # Hot generated symbols inside slint_generatedReaderPrerenderWindow must be kept.
        self.assertEqual(
            classify(
                "weread.o",
                "_ZN1",
                "weread::ui::slint_generatedReaderPrerenderWindow::AppWindow::new",
                hot,
            ),
            30,
        )
        self.assertEqual(
            classify(
                "weread.o",
                "_ZN2",
                "weread::ui::slint_generatedReaderPrerenderWindow::LibraryModel::get_books",
                hot,
            ),
            30,
        )
        self.assertEqual(
            classify(
                "weread.o",
                "_ZN3",
                "<weread::ui::slint_generatedReaderPrerenderWindow::InnerLibraryScreen_root_144 as i_slint_core::item_tree::ItemTree>::visit_children_item",
                hot,
            ),
            31,
        )

        # Cold generated symbols must remain excluded.
        self.assertIsNone(
            classify(
                "weread.o",
                "_ZN4",
                "weread::ui::slint_generatedReaderPrerenderWindow::ReaderModel::get_lines",
                hot,
            )
        )
        self.assertIsNone(
            classify(
                "weread.o",
                "_ZN5",
                "weread::ui::slint_generatedReaderPrerenderWindow::ReaderPrerenderWindow::new",
                hot,
            )
        )
        self.assertIsNone(
            classify(
                "weread.o",
                "_ZN6",
                "<weread::ui::slint_generatedReaderPrerenderWindow::InnerReaderScreen_root_88 as i_slint_core::item_tree::ItemTree>::layout_info",
                hot,
            )
        )

    def test_classify_hot_and_cold_crates(self):
        hot = {"InnerAppWindow"}
        classify = self.mod.classify_startup_phase

        self.assertEqual(
            classify(
                "lib.o",
                "_ZN7",
                "<[u8] as i_slint_renderer_software::target_pixel_buffer::TargetPixel>::blend",
                hot,
            ),
            60,
        )
        self.assertEqual(
            classify(
                "lib.o",
                "_ZN8",
                "weread::app::session_restore::restore_initial_route",
                hot,
            ),
            40,
        )
        self.assertEqual(
            classify(
                "lib.o",
                "_ZN9",
                "<slint_backend_kindle::platform::KindlePlatform as i_slint_core::platform::Platform>::create_window_adapter",
                hot,
            ),
            20,
        )
        self.assertEqual(
            classify(
                "lib.o",
                "_ZN9b",
                "std::sys::backtrace::__rust_begin_short_backtrace::<weread::app::library::worker>",
                hot,
            ),
            10,
        )
        self.assertIsNone(
            classify("lib.o", "_ZN10", "weread::app::reading::open_chapter", hot)
        )
        self.assertIsNone(
            classify("lib.o", "_ZN11", "weread::app::image_raster::prepare_scene", hot)
        )
        self.assertIsNone(
            classify("lib.o", "_ZN12", "png::decoder::Decoder::read_info", hot)
        )
        self.assertIsNone(
            classify("lib.o", "_ZN13", "tokio::runtime::builder::Builder::build", hot)
        )

    def test_ring_exclusion_does_not_drop_string_reordering_or_sqlite_symbols(self):
        hot = {"InnerAppWindow"}
        classify = self.mod.classify_startup_phase

        self.assertEqual(
            classify(
                "liblibsqlite3_sys.rlib(sqlite3.o)",
                "sqlite3VdbeMemStringify",
                "sqlite3VdbeMemStringify",
                hot,
            ),
            50,
        )
        self.assertEqual(
            classify(
                "weread.harfrust.o",
                "_RN_reord",
                "harfrust::hb::ot_shaper_indic::initial_reordering",
                hot,
            ),
            60,
        )
        self.assertEqual(
            classify(
                "weread.alloc.o",
                "_RN_str",
                "<alloc::string::String as core::fmt::Display>::fmt",
                hot,
            ),
            10,
        )
        self.assertEqual(
            classify(
                "weread.o",
                "_RN_vecmodel",
                "<i_slint_core::model::VecModel<i_slint_core::string::SharedString> as i_slint_core::model::Model>::row_data",
                hot,
            ),
            32,
        )
        # Actual ring crate symbols must remain excluded.
        self.assertIsNone(
            classify("libring.rlib(ring.o)", "_RN_ring", "ring::aead::open_in_place", hot)
        )
        self.assertIsNone(
            classify(
                "libring.rlib(x25519.o)",
                "ring_core_0_17_14__x25519_NEON",
                "ring_core_0_17_14__x25519_NEON",
                hot,
            )
        )

    def test_cold_object_cgu_does_not_exclude_hot_generic_monomorphizations(self):
        hot = {"InnerAppWindow"}
        classify = self.mod.classify_startup_phase

        self.assertEqual(
            classify(
                "weread.gimli-1234.rcgu.o",
                "_RN_grow",
                "<alloc::raw_vec::RawVecInner>::grow_amortized",
                hot,
            ),
            10,
        )
        self.assertEqual(
            classify(
                "weread.pulldown_cmark-5678.rcgu.o",
                "_RN_rawtable",
                "<hashbrown::raw::RawTableInner>::fallible_with_capacity::<alloc::alloc::Global>",
                hot,
            ),
            60,
        )

    def test_text_unlikely_keeps_startup_initializers_and_excludes_panics_and_cold_screens(self):
        hot = {"InnerAppWindow", "InnerLibraryScreen_root_144"}
        classify = self.mod.classify_startup_phase

        self.assertEqual(
            classify(
                "weread.o",
                "_RN_oncebox_hot",
                "<once_cell::race::once_box::OnceBox<[vtable::VOffset<weread::ui::slint_generatedReaderPrerenderWindow::InnerLibraryScreen_root_144>]>>::init",
                hot,
                is_unlikely=True,
            ),
            31,
        )
        self.assertIsNone(
            classify(
                "weread.o",
                "_RN_oncebox_cold",
                "<once_cell::race::once_box::OnceBox<[vtable::VOffset<weread::ui::slint_generatedReaderPrerenderWindow::InnerReaderScreen_root_88>]>>::init",
                hot,
                is_unlikely=True,
            )
        )
        self.assertEqual(
            classify(
                "weread.o",
                "_RN_oncelock",
                "<std::sync::once_lock::OnceLock<std::collections::hash::map::HashMap<&str, u32>>>::initialize",
                hot,
                is_unlikely=True,
            ),
            10,
        )
        self.assertEqual(
            classify(
                "weread.o",
                "_RN_grow_one",
                "<alloc::raw_vec::RawVec<u8>>::grow_one",
                hot,
                is_unlikely=True,
            ),
            10,
        )
        self.assertEqual(
            classify(
                "weread.o",
                "_RN_rehash",
                "<hashbrown::raw::RawTable<usize>>::reserve_rehash::<hashbrown::map::make_hasher>",
                hot,
                is_unlikely=True,
            ),
            60,
        )
        self.assertIsNone(
            classify(
                "weread.o",
                "_RN_panic",
                "alloc::sync::panic_arc_overflow",
                hot,
                is_unlikely=True,
            )
        )
        self.assertIsNone(
            classify(
                "weread.o",
                "_RN_assert",
                "<alloc::vec::Vec<_, _>>::insert_mut::assert_failed",
                hot,
                is_unlikely=True,
            )
        )

    def test_pagemap_startup_spillover_symbols_are_classified(self):
        hot = {"InnerAppWindow"}
        classify = self.mod.classify_startup_phase

        self.assertEqual(
            classify("weread.o", "_RN_fc", "<fontconfig_sys::Fc>::open", hot), 40
        )
        self.assertEqual(
            classify(
                "weread.o",
                "_RN_libload",
                "<libloading::os::unix::Library>::get_impl::<unsafe extern \"C\" fn()>",
                hot,
            ),
            40,
        )
        self.assertEqual(
            classify("weread.o", "_RN_parl", "<parlance::language::Language>::script", hot),
            40,
        )
        self.assertEqual(
            classify(
                "weread.o",
                "_RN_chrono",
                "<chrono::format::strftime::StrftimeItems as core::iter::traits::iterator::Iterator>::next",
                hot,
            ),
            40,
        )
        self.assertEqual(
            classify(
                "weread.o",
                "_RN_path",
                "i_slint_renderer_software::path::render_path_with_style::<rgb::Rgb<u8>>",
                hot,
            ),
            60,
        )
        self.assertEqual(
            classify(
                "weread.o",
                "_RN_glyf",
                "<skrifa::outline::glyf::FreeTypeScaler as skrifa::outline::glyf::Scaler>::load_simple",
                hot,
            ),
            60,
        )
        self.assertEqual(
            classify("weread.o", "_RN_lower", "<str>::to_lowercase", hot), 10
        )
        self.assertEqual(
            classify("weread.o", "_RN_radix", "<u32>::from_ascii_bytes_radix_impl", hot),
            10,
        )
        self.assertEqual(
            classify("weread.o", "_RN_pubfont", "weread::publish_font", hot), 20
        )
        self.assertEqual(
            classify(
                "weread.o", "_RN_regfont", "weread::register_bundled_font_direct", hot
            ),
            20,
        )
        self.assertIsNone(
            classify("weread.o", "_RN_capwin", "weread::capture_window", hot)
        )
        self.assertEqual(
            classify(
                "liblibsqlite3_sys.rlib(sqlite3.o)",
                "sqlite3RtreeInit",
                "sqlite3RtreeInit",
                hot,
            ),
            50,
        )
        self.assertIsNone(
            classify(
                "liblibsqlite3_sys.rlib(sqlite3.o)",
                "sqlite3Fts3Incrmerge",
                "sqlite3Fts3Incrmerge",
                hot,
            )
        )
        self.assertEqual(
            classify(
                "weread.o",
                "_RN_lyonp",
                "<lyon_path::builder::WithSvg<lyon_path::path::BuilderImpl>>::insert_move_to",
                hot,
            ),
            60,
        )
        self.assertEqual(
            classify(
                "weread.o",
                "_RN_u8as",
                "<u8 as <[_]>::to_vec_in::ConvertVec>::to_vec::<alloc::alloc::Global>",
                hot,
            ),
            10,
        )
        self.assertEqual(
            classify(
                "weread.o",
                "_RN_u32de",
                "<u32 as serde_core::de::Deserialize>::deserialize::<&mut serde_json::de::Deserializer<serde_json::read::StrRead>>",
                hot,
            ),
            50,
        )
        self.assertEqual(
            classify(
                "weread.o",
                "_RN_tm",
                "<weread::reader::TextMetrics>::from_static_font",
                hot,
            ),
            40,
        )
        self.assertEqual(
            classify("weread.o", "_RN_nb", "anyhow::error::no_backtrace", hot), 10
        )
        self.assertEqual(
            classify(
                "weread.o",
                "_RN_glob",
                "<weread::ui::slint_generatedReaderPrerenderWindow::ReaderModel as i_slint_core::api::Global<weread::ui::slint_generatedReaderPrerenderWindow::AppWindow>>::get",
                hot,
            ),
            30,
        )
        self.assertEqual(
            classify(
                "weread.o",
                "_RN_sort_hot",
                "core::slice::sort::stable::quicksort::quicksort::<std::path::PathBuf, fn>",
                hot,
            ),
            10,
        )
        self.assertIsNone(
            classify(
                "weread.o",
                "_RN_sort_cold",
                "core::slice::sort::stable::quicksort::quicksort::<(u32, weread::jobs::DownloadPlanEntry), fn>",
                hot,
            )
        )


if __name__ == "__main__":
    unittest.main()

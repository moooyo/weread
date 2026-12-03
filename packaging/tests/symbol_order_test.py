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


if __name__ == "__main__":
    unittest.main()

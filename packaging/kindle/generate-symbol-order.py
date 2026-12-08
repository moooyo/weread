#!/usr/bin/env python3
"""Generate an LLD --symbol-ordering-file for ARMv7l Kindle WeRead builds.

Delegates map parsing, Slint component-graph pruning, and startup-phase
ordering to `third_party/kindle-dev-kit/linker/generate_symbol_order.py`.
"""

from __future__ import annotations

import argparse
from pathlib import Path
import sys

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "third_party/kindle-dev-kit/linker"))
import generate_symbol_order as kit_order  # noqa: E402

WEREAD_PROFILE: dict[str, object] = {
    "hot_root_prefixes": [
        "InnerAppWindow",
        "InnerLibraryScreen_root",
        "InnerCoverArt_root",
    ],
    "cold_screen_tokens": [
        "ReaderScreen",
        "ReaderMenu",
        "ReaderContents",
        "InnerReaderPrerenderWindow",
        "ArticleScreen",
        "ArticleMenu",
        "StatisticsScreen",
        "StatisticsPeriod",
        "SettingsScreen",
        "SettingItem",
        "SearchScreen",
        "LoginScreen",
        "DetailScreen",
        "DetailContent",
        "PublicationScreen",
        "PublicationItem",
        "SleepScreen",
        "TouchKeyboard",
        "ThoughtPopup",
        "SelectionPopup",
        "PageTurnChoices",
        "DashedUnderline",
        "ThoughtCard",
        "ReaderModel",
        "ArticleModel",
        "DetailModel",
        "LoginModel",
        "SearchModel",
        "AuxiliaryModel",
        "SleepScreenModel",
        "dialog_kind",
        "dialog-outside",
        "Component_reader",
        "Component_article",
        "Component_statistics",
        "Component_settings",
        "Component_search",
        "Component_login",
        "Component_detail",
        "Component_publication",
        "Component_sleep",
        "Component_thought",
        "Component_selection",
        "Component_keycap",
        "Component_touchkeyboard",
        "Component_settingitem",
    ],
    "cold_slint_tail_tokens": [
        "ReaderScreen",
        "ReaderMenu",
        "ReaderContents",
        "ReaderPrerenderWindow",
        "ReaderModel",
        "Article",
        "Statistics",
        "Settings",
        "Search",
        "Login",
        "Detail",
        "Publication",
        "Sleep",
        "TouchKeyboard",
        "Thought",
        "Selection",
    ],
    "cold_symbol_exclude": [
        "weread::store::chapter_state",
    ],
    "hot_unlikely_tokens": [
        "weread::app::App>::",
        "weread::app::session_restore::",
    ],
    "startup_global_models": [
        "ReaderModel",
        "ArticleModel",
        "DetailModel",
        "LoginModel",
        "SearchModel",
        "AuxiliaryModel",
        "SleepScreenModel",
    ],
    "app_boot_prefixes": [
        "weread::main",
        "weread::platform::",
        "weread::app::App",
        "weread::app::session_restore",
        "weread::app::library",
        "weread::startup",
    ],
    "app_shaping_prefixes": [
        "weread::reader::layout_budget",
        "weread::reader::TextMetrics",
        "weread::source::types::AuthSession",
        "weread::source::login::LoginFlow>::new",
        "weread::i18n",
        "sha2::",
        "digest::",
        "generic_array::",
        "chrono::",
        "parlance::",
    ],
    "app_store_prefixes": [
        "weread::store",
    ],
}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app-rs", required=True, type=Path)
    parser.add_argument("--map", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument(
        "--trace-symbols",
        type=Path,
        help="Optional real-device cold-start canonical symbol trace",
    )
    args = parser.parse_args(argv)

    trace_set = kit_order.load_trace_symbols(args.trace_symbols) if args.trace_symbols else None
    ordered, stats = kit_order.generate_order_with_stats(
        args.map, WEREAD_PROFILE, args.app_rs, trace_symbols=trace_set
    )
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(
        "\n".join(ordered) + ("\n" if ordered else ""), encoding="utf-8"
    )
    if trace_set is not None:
        print(
            f"wrote {stats['symbols']} symbols "
            f"(tier0_trace={stats['trace_symbols']} syms / {stats['trace_bytes'] / (1024 * 1024):.2f} MB, "
            f"tier1_fallback={stats['fallback_bytes'] / (1024 * 1024):.2f} MB, "
            f"total={stats['total_bytes'] / (1024 * 1024):.2f} MB, "
            f"hot_inners={stats['hot_inners']}) to {args.output}"
        )
    else:
        print(
            f"wrote {stats['symbols']} symbols "
            f"({stats['hot_bytes'] / (1024 * 1024):.2f} MB / "
            f"{stats['total_bytes'] / (1024 * 1024):.2f} MB, "
            f"hot_inners={stats['hot_inners']}) to {args.output}"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

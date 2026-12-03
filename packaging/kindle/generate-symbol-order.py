#!/usr/bin/env python3
"""Generate an LLD --symbol-ordering-file that packs cold-startup functions
contiguously at the beginning of `.text` for ARMv7l Kindle builds.

Pass 1 links the Kindle binary with `rust-lld` and `--Map=<map_path>` (and an
empty ordering file so crate metadata hashes remain identical across passes).
This script then walks the Slint-generated `app.rs` component graph from
`InnerAppWindow` and `InnerLibraryScreen_root` (pruning cold screens such as
reader, article, statistics, settings, search, login, detail, publication,
sleep, and touch keyboard) and matches exact mangled symbols from `<map_path>`
in chronological startup phase order.
"""

from __future__ import annotations

import argparse
import re
from collections import defaultdict, deque
from pathlib import Path

COLD_SCREEN_TOKENS = (
    "ReaderScreen",
    "ReaderMenu",
    "ReaderContents",
    "ReaderPrerenderWindow",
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
)

COLD_SYMBOL_EXCLUDE = (
    "weread::app::reading",
    "weread::app::article",
    "weread::app::auxiliary",
    "weread::app::thoughts",
    "weread::app::book_images",
    "weread::app::sleep_screen",
    "weread::app::backend",
    "weread::app::reporting",
    "weread::app::system_settings",
    "weread::app::managed_lifecycle",
    "weread::reader",
    "weread::article",
    "weread::epub",
    "weread::import",
    "weread::source::client",
    "weread::source::content",
    "weread::source::report",
    "weread::jobs",
    "weread::book_assets",
    "reqwest",
    "hyper",
    "rustls",
    "ring",
    "webpki",
    "h2::",
    "tower",
    "scraper",
    "html5ever",
    "markup5ever",
    "selectors",
    "cssparser",
    "zip::",
    "qrcode",
    "roxmltree",
    "flate2",
    "miniz_oxide",
    "zlib_rs",
    "zune_jpeg",
    "gif::",
    "image_webp",
    "moxcms",
    "png::",
    "fdeflate",
    "pulldown_cmark",
    "item_element_infos",
    "accessible_string_property",
    "accessibility_action",
    "supported_accessibility_actions",
    "backtrace",
    "gimli",
    "addr2line",
    "object::",
    "core::fmt::float",
    "core::num::flt2dec",
    "core::num::dec2flt",
    "drop_in_place",
    "Debug>::fmt",
    "Display>::fmt",
)

HEX_ROW_RE = re.compile(
    r"^\s*([0-9a-fA-F]+)\s+([0-9a-fA-F]+)\s+([0-9a-fA-F]+)\s+(\d+) (.*)$"
)
INNER_BLOCK_RE = re.compile(
    r"(?m)^[ \t]*(?:struct|impl(?:\s*<[^>]*>)?(?:\s+[\w:<>]+\s+for)?)\s+(Inner[A-Za-z0-9_]+)"
)
INNER_IDENT_RE = re.compile(r"\bInner[A-Za-z0-9_]+\b")


def collect_hot_slint_inners(app_rs: Path) -> set[str]:
    text = app_rs.read_text(errors="replace")
    matches = list(INNER_BLOCK_RE.finditer(text))
    all_inners: set[str] = set()
    refs: dict[str, set[str]] = defaultdict(set)
    bodies: dict[str, list[str]] = defaultdict(list)

    for idx, match in enumerate(matches):
        owner = match.group(1)
        all_inners.add(owner)
        start = match.start()
        end = matches[idx + 1].start() if idx + 1 < len(matches) else len(text)
        body = text[start:end]
        bodies[owner].append(body)
        for ref in INNER_IDENT_RE.findall(body):
            if ref != owner:
                refs[owner].add(ref)

    def is_cold(name: str) -> bool:
        if name in ("InnerAppWindow", "InnerLibraryScreen_root", "InnerCoverArt_root"):
            return False
        low = name.lower()
        if any(tok.lower() in low for tok in COLD_SCREEN_TOKENS):
            return True
        joined = "\n".join(bodies.get(name, ()))
        return any(tok in joined for tok in COLD_SCREEN_TOKENS)

    hot: set[str] = set()
    queue: deque[str] = deque()
    for root in ("InnerAppWindow", "InnerLibraryScreen_root", "InnerCoverArt_root"):
        if root in all_inners:
            hot.add(root)
            queue.append(root)
    while queue:
        cur = queue.popleft()
        for nxt in refs.get(cur, ()):
            if nxt not in hot and not is_cold(nxt):
                hot.add(nxt)
                queue.append(nxt)
    return hot


def parse_lld_text_symbols(map_path: Path) -> list[tuple[int, str, str, str]]:
    in_text = False
    entries: list[tuple[int, str, str, str]] = []
    cur_obj = ""
    cur_sz = 0
    cur_mangled: str | None = None

    with map_path.open("r", errors="replace") as handle:
        for line in handle:
            match = HEX_ROW_RE.match(line)
            if not match:
                continue
            _, _, sz_hex, _, rest = match.groups()
            size = int(sz_hex, 16)
            lead = len(rest) - len(rest.lstrip(" "))
            text = rest.strip()
            if lead == 0:
                in_text = text == ".text"
                cur_mangled = None
                continue
            if not in_text:
                continue
            if lead == 8 and ":(" in text and text.endswith(")"):
                cur_obj, cur_sec = text.split(":(", 1)
                cur_sec = cur_sec[:-1]
                cur_sz = size
                if cur_sec.startswith(".text.unlikely."):
                    cur_mangled = None
                    cur_sz = 0
                elif cur_sec.startswith(".text."):
                    cur_mangled = cur_sec[6:]
                else:
                    cur_mangled = None
            elif lead == 16 and text and not text.startswith("$"):
                if cur_sz == 0 and cur_mangled is None:
                    continue
                mangled = cur_mangled if cur_mangled else text
                use_sz = size if size > 0 else cur_sz
                entries.append((use_sz, cur_obj, mangled, text))
                if cur_mangled:
                    cur_mangled = None
                    cur_sz = 0
    return entries


def normalize_demangled(symbol: str) -> str:
    stripped = symbol.lstrip("<& ")
    return stripped[4:] if stripped.startswith("mut ") else stripped


def classify_startup_phase(
    obj: str, mangled: str, demangled: str, hot_inners: set[str]
) -> int | None:
    if any(pat in demangled or pat in obj for pat in COLD_SYMBOL_EXCLUDE):
        return None
    ndm = normalize_demangled(demangled)

    if "slint_generated" in demangled:
        match = INNER_IDENT_RE.search(demangled)
        if match:
            return 3 if match.group(0) in hot_inners else None
        if any(
            cold in demangled
            for cold in (
                "Reader",
                "Article",
                "Statistics",
                "Settings",
                "Search",
                "Login",
                "Detail",
                "Publication",
                "Sleep",
            )
        ):
            return None
        return 3

    if (
        "libc.a" in obj
        or "crt" in obj
        or "libcompiler_builtins" in obj
        or mangled in ("_start", "main", "__libc_start_main")
    ):
        return 0
    if ndm.startswith(
        (
            "__rustc::",
            "std::rt",
            "std::sys",
            "std::env",
            "std::io",
            "std::fs",
            "std::path",
            "std::thread",
            "std::sync",
            "std::ffi",
            "std::time",
            "alloc::raw_vec",
            "alloc::vec",
            "alloc::alloc",
            "alloc::string",
            "alloc::sync",
            "alloc::rc",
            "core::slice::",
            "core::str::",
        )
    ):
        return 1
    if ndm.startswith(
        (
            "weread::main",
            "clap",
            "weread::platform",
            "weread::preferences",
            "weread::diagnostics",
            "slint_backend_kindle",
            "log::",
        )
    ):
        return 2
    if ndm.startswith(
        (
            "i_slint_core::window",
            "i_slint_core::properties",
            "i_slint_core::item",
            "i_slint_core::model",
            "i_slint_core::layout",
            "i_slint_core::graphics::image",
            "i_slint_core::lengths",
            "i_slint_core::string",
            "i_slint_core::sharedvector",
            "i_slint_core::slice",
            "i_slint_core::context",
            "i_slint_core::timers",
            "slint::",
            "taffy::",
            "vtable::",
            "once_cell::",
            "pin_weak::",
        )
    ):
        return 3
    if ndm.startswith(
        (
            "weread::glyph_cache",
            "weread::cache",
            "weread::app::library",
            "weread::app::App",
            "weread::app::Startup",
            "weread::app::lighting",
            "weread::i18n",
            "sha2::",
            "fontique::",
            "owned_ttf_parser::",
            "ttf_parser::",
        )
    ):
        return 4
    if (
        "libsqlite3" in obj
        or demangled.startswith("sqlite3")
        or ndm.startswith(
            (
                "rusqlite::",
                "weread::store",
                "serde_json::",
                "tokio::runtime",
                "mio::",
                "parking_lot",
            )
        )
    ):
        return 5
    if ndm.startswith(
        (
            "i_slint_renderer_software",
            "i_slint_core::textlayout",
            "parley::",
            "harfrust::",
            "skrifa::",
            "read_fonts::",
            "icu_",
            "swash::",
            "zeno::",
            "clru::",
            "hashbrown::",
        )
    ):
        return 6
    return None


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app-rs", required=True, type=Path)
    parser.add_argument("--map", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()

    hot_inners = collect_hot_slint_inners(args.app_rs)
    entries = parse_lld_text_symbols(args.map)

    buckets: dict[int, list[str]] = defaultdict(list)
    phase_bytes: dict[int, int] = defaultdict(int)
    seen: set[str] = set()
    total_bytes = sum(entry[0] for entry in entries)

    for size, obj, mangled, demangled in entries:
        if mangled in seen:
            continue
        phase = classify_startup_phase(obj, mangled, demangled, hot_inners)
        if phase is not None:
            seen.add(mangled)
            buckets[phase].append(mangled)
            phase_bytes[phase] += size

    args.output.parent.mkdir(parents=True, exist_ok=True)
    with args.output.open("w", encoding="utf-8") as out:
        hot_bytes = 0
        for phase in sorted(buckets):
            hot_bytes += phase_bytes[phase]
            for symbol in buckets[phase]:
                out.write(f"{symbol}\n")
    print(
        f"wrote {len(seen)} symbols ({hot_bytes / (1024 * 1024):.2f} MB / "
        f"{total_bytes / (1024 * 1024):.2f} MB, hot_inners={len(hot_inners)}) to {args.output}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

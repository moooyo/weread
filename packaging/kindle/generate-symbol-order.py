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

HOT_ROOT_PREFIXES = (
    "InnerAppWindow",
    "InnerLibraryScreen_root",
    "InnerCoverArt_root",
)

COLD_SCREEN_TOKENS = (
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
)

COLD_SLINT_TAIL_TOKENS = (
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
    "PageTurnChoices",
    "DashedUnderline",
    "Keycap",
    "AuxiliaryModel",
)

COLD_SYMBOL_EXCLUDE = (
    "weread::app::reading",
    "weread::app::article",
    "weread::app::auxiliary",
    "weread::app::thoughts",
    "weread::app::book_images",
    "weread::app::image_preparation",
    "weread::app::image_processing",
    "weread::app::image_raster",
    "weread::app::underline_projection",
    "weread::app::sleep_screen",
    "weread::app::backend",
    "weread::app::system_settings",
    "weread::app::managed_lifecycle",
    "weread::app::managed_sleep",
    "weread::reader::paginator",
    "weread::reader::text",
    "weread::reader::markdown",
    "weread::article",
    "weread::statistics",
    "weread::demo",
    "weread::download_diagnostics",
    "weread::epub",
    "weread::import",
    "weread::app::reporting",
    "weread::jobs",
    "weread::capture_window",
    "weread::source::client",
    "weread::source::content",
    "weread::source::report",
    "weread::book_assets",
    "weread::store::chapter_state",
    "i_slint_core::accessibility",
    "i_slint_renderer_software::path",
    "skrifa::outline::glyf",
    "skrifa::outline::autohint",
    "skrifa::outline::varc",
    "zeno::stroke",
    "zeno::path_data",
    "sqlite3Fts",
    "sqlite3Rtree",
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
    "weezl::",
    "image_webp",
    "moxcms",
    "png::",
    "fdeflate",
    "pulldown_cmark",
    "item_element_infos",
    "accessible_string_property",
    "accessibility_action",
    "supported_accessibility_actions",
    "backtrace_rs",
    "std::backtrace::",
    "gimli",
    "addr2line",
    "object::",
    "core::fmt::float",
    "core::num::flt2dec",
    "core::num::dec2flt",
    "core::slice::sort::stable",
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
SLINT_MOD_PREFIX_RE = re.compile(r"slint_generated[A-Za-z0-9_]+::")


def is_hot_root_inner(name: str) -> bool:
    return any(
        name == prefix or name.startswith(prefix + "_")
        for prefix in HOT_ROOT_PREFIXES
    )


def extract_brace_block(text: str, start: int) -> str:
    """Return the exact balanced `{ ... }` block starting at or after `start`."""
    brace = text.find("{", start)
    if brace == -1:
        return ""
    depth = 0
    in_str = False
    escape = False
    for idx in range(brace, len(text)):
        ch = text[idx]
        if in_str:
            if escape:
                escape = False
            elif ch == "\\":
                escape = True
            elif ch == '"':
                in_str = False
            continue
        if ch == '"':
            in_str = True
        elif ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return text[start : idx + 1]
    return text[start:]


def collect_hot_slint_inners(app_rs: Path) -> set[str]:
    text = app_rs.read_text(errors="replace")
    matches = list(INNER_BLOCK_RE.finditer(text))
    all_inners: set[str] = set()
    refs: dict[str, set[str]] = defaultdict(set)
    bodies: dict[str, list[str]] = defaultdict(list)

    for match in matches:
        owner = match.group(1)
        all_inners.add(owner)
        body = extract_brace_block(text, match.start())
        bodies[owner].append(body)
        for ref in INNER_IDENT_RE.findall(body):
            if ref != owner:
                refs[owner].add(ref)

    def is_cold(name: str) -> bool:
        if is_hot_root_inner(name):
            return False
        low = name.lower()
        if any(tok.lower() in low for tok in COLD_SCREEN_TOKENS):
            return True
        joined = "\n".join(bodies.get(name, ()))
        return any(tok in joined for tok in COLD_SCREEN_TOKENS)

    hot: set[str] = set()
    queue: deque[str] = deque()
    for root in sorted(all_inners):
        if is_hot_root_inner(root):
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
        tail = SLINT_MOD_PREFIX_RE.sub("", demangled)
        if "i_slint_core::model::repeater::Conditional<" in demangled:
            return 30
        inners = INNER_IDENT_RE.findall(tail)
        if inners:
            if all(inner in hot_inners for inner in inners):
                if any(inner == "InnerAppWindow" for inner in inners):
                    return 30
                return 31
            # AppWindow::new() initializes every global Inner*Model struct once.
            if all(
                inner in hot_inners or inner.endswith("Model")
                for inner in inners
            ) and ("::init" in tail or "::new" in tail):
                return 30
            return None
        if any(cold in tail for cold in COLD_SLINT_TAIL_TOKENS):
            return None
        return 30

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
            "std::collections",
            "std::hash",
            "std::panicking",
            "std::process",
            "std::os::",
            "std::cell",
            "std::ptr",
            "std::mem",
            "std::fmt",
            "alloc::raw_vec",
            "alloc::vec",
            "alloc::alloc",
            "alloc::string",
            "alloc::sync",
            "alloc::rc",
            "alloc::collections",
            "alloc::boxed",
            "alloc::slice",
            "alloc::fmt",
            "core::slice::",
            "core::str::",
            "core::ptr::",
            "core::mem::",
            "core::ops::",
            "core::iter::",
            "core::option::",
            "core::result::",
            "core::hash::",
            "core::fmt::",
            "core::num::",
            "core::char::",
            "core::unicode::",
            "core::cell::",
            "core::cmp::",
            "core::panicking::",
            "core::array::",
            "core::ascii::",
        )
    ):
        return 10
    if "slint_backend_kindle::" in demangled or ndm.startswith(
        (
            "weread::main",
            "weread::run",
            "weread::Arguments",
            "weread::BundledFonts",
            "weread::initialize_startup_fonts",
            "weread::load_custom_fonts",
            "weread::install_shutdown_signals",
            "weread::default_data_dir",
            "weread::startup_mark",
            "weread::StartupLibraryFrame",
            "weread::font_budget",
            "weread::glyph_budget",
            "weread::glyph_cff",
            "weread::input",
            "weread::domain",
            "weread::session",
            "weread::ui::",
            "clap",
            "anstyle",
            "weread::platform",
            "weread::preferences",
            "weread::diagnostics",
            "slint_backend_kindle",
            "linux_raw_sys",
            "rustix::",
            "nix::",
            "libc::",
            "memmap2::",
            "bytemuck::",
            "bitflags::",
            "log::",
        )
    ):
        return 20
    if (
        "i_slint_renderer_software::" in demangled
        or "i_slint_core::textlayout::" in demangled
        or ndm.startswith(
            (
                "i_slint_renderer_software",
                "i_slint_core::textlayout",
                "parley::",
                "harfrust::",
                "skrifa::",
                "read_fonts::",
                "font_types::",
                "icu_",
                "swash::",
                "zeno::",
                "clru::",
                "hashbrown::",
                "unicode_bidi::",
                "unicode_linebreak::",
                "unicode_script::",
                "unicode_properties::",
                "unicode_segmentation::",
                "yazi::",
                "zune_inflate::",
                "ahash::",
                "foldhash::",
                "siphasher::",
            )
        )
    ):
        return 60
    if "i_slint_core::" in demangled or "i_slint_common::" in demangled or ndm.startswith(
        (
            "i_slint_core",
            "i_slint_common",
            "slint::",
            "taffy::",
            "vtable::",
            "once_cell::",
            "pin_weak::",
            "euclid::",
            "rgb::",
            "const_field_offset::",
            "field_offset::",
            "scoped_tls_hkt::",
            "slab::",
            "smallvec::",
            "tinyvec::",
        )
    ):
        return 32
    if (
        "weread::app::" in demangled
        or mangled in ("K256", "K512")
        or ndm.startswith(
            (
                "weread::glyph_cache",
                "weread::cache",
                "weread::app",
                "weread::reader::layout_budget",
                "weread::i18n",
                "sha2::",
                "fontique::",
                "owned_ttf_parser::",
                "ttf_parser::",
            )
        )
    ):
        return 40
    if (
        "libsqlite3" in obj
        or demangled.startswith("sqlite3")
        or ndm.startswith(
            (
                "rusqlite::",
                "fallible_iterator::",
                "fallible_streaming_iterator::",
                "weread::store",
                "serde_json::",
                "serde_core::",
                "serde::",
                "itoa::",
                "ryu::",
                "tokio::runtime::builder",
                "tokio::runtime::context",
                "tokio::runtime::handle",
                "tokio::runtime::scheduler",
                "mio::",
                "parking_lot",
            )
        )
    ):
        return 50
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

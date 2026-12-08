#!/usr/bin/env python3
"""Generate an LLD --symbol-ordering-file for ARMv7l Kindle WeRead builds.

Delegates map parsing and startup-phase ordering to
`third_party/kindle-dev-kit/linker/generate_symbol_order.py`.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys

REPO_ROOT = Path(__file__).resolve().parents[2]
PROFILE_PATH = Path(__file__).resolve().parent / "symbol-order-profile.json"
sys.path.insert(0, str(REPO_ROOT / "third_party/kindle-dev-kit/linker"))
import generate_symbol_order as kit_order  # noqa: E402

WEREAD_PROFILE: dict[str, object] = json.loads(PROFILE_PATH.read_text(encoding="utf-8"))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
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
        args.map, WEREAD_PROFILE, None, trace_symbols=trace_set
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
            f"total={stats['total_bytes'] / (1024 * 1024):.2f} MB) to {args.output}"
        )
    else:
        print(
            f"wrote {stats['symbols']} symbols "
            f"({stats['hot_bytes'] / (1024 * 1024):.2f} MB / "
            f"{stats['total_bytes'] / (1024 * 1024):.2f} MB) to {args.output}"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

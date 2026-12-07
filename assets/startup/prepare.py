"""Rasterize the native startup labels from the existing bundled font and translations."""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
from pathlib import Path
import sys

import PIL


SPLASH_TOOL_MODULE = (
    Path(__file__).resolve().parents[2]
    / "third_party/kindle-dev-kit/tools/prepare_startup_splash.py"
)

LABELS = (
    ("app-name", "app_name", 54, 0),
    ("starting", "startup_starting", 40, 0),
    ("fonts", "startup_fonts", 30, 68),
    ("display", "startup_display", 30, 68),
    ("library", "startup_library", 30, 68),
)


def _load_splash_tool():
    spec = importlib.util.spec_from_file_location(
        "kindle_dev_kit_prepare_startup_splash", SPLASH_TOOL_MODULE
    )
    if spec is None or spec.loader is None:
        raise ImportError(f"Unable to load shared startup splash tool: {SPLASH_TOOL_MODULE}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def prepare(font_path: Path, strings_path: Path, output_dir: Path) -> None:
    splash_tool = _load_splash_tool()
    strings = json.loads(strings_path.read_text(encoding="utf-8"))
    compressed_font = font_path.read_bytes()
    font_data = splash_tool.load_font_bytes(font_path)
    records = []
    output_dir.mkdir(parents=True, exist_ok=True)
    for name, key, size, shade in LABELS:
        label = strings[key]
        if not isinstance(label, str) or not label.strip():
            raise ValueError(f"Startup translation must contain text: {key}")
        spec = splash_tool.SplashItemSpec(
            name=name,
            text=label,
            font_size=size,
            padding=6,
            foreground=shade,
            background=255,
        )
        width, height, asset = splash_tool.render_text_to_gray(font_data, spec)
        path = output_dir / f"{name}.gray"
        path.write_bytes(asset)
        records.append(
            {
                "file": path.name,
                "translation_key": key,
                "translation_sha256": hashlib.sha256(label.encode("utf-8")).hexdigest(),
                "font_size_px": size,
                "foreground_gray": shade,
                "width": width,
                "height": height,
                "sha256": hashlib.sha256(asset).hexdigest(),
            }
        )
    manifest = {
        "format_version": splash_tool.FORMAT_VERSION,
        "encoding": "little-endian u32 width, u32 height, then row-major grayscale u8 pixels",
        "source_font": font_path.name,
        "source_font_sha256": hashlib.sha256(compressed_font).hexdigest(),
        "font_license": "OFL-1.1; see assets/fonts/OFL.txt and assets/fonts/NOTICES.txt",
        "tool": f"Pillow {PIL.__version__}",
        "images": records,
    }
    (output_dir / "manifest.json").write_text(
        json.dumps(manifest, indent=2) + "\n", encoding="utf-8"
    )


def main() -> None:
    root = Path(__file__).resolve().parents[2]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--font", type=Path, default=root / "assets/fonts/NotoSansSC-Regular.otf.gz")
    parser.add_argument("--strings", type=Path, default=root / "assets/i18n/zh-CN.json")
    parser.add_argument("--output", type=Path, default=Path(__file__).resolve().parent)
    args = parser.parse_args()
    prepare(args.font, args.strings, args.output)


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Check the resolved features of the everyday Kindle build without compiling it."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
TARGET = "armv7-unknown-linux-musleabihf"


class KindleBuildTests(unittest.TestCase):
    def test_release_uses_exact_pose_without_experimental_features(self):
        with tempfile.TemporaryDirectory() as temporary:
            fixture = Path(temporary)
            build_script = fixture / "scripts/build-kindle.sh"
            build_script.parent.mkdir()
            shutil.copyfile(ROOT / "scripts/build-kindle.sh", build_script)
            kit_lib = fixture / "third_party/kindle-dev-kit/sh/kindle-cross-build-lib.sh"
            kit_lib.parent.mkdir(parents=True)
            shutil.copyfile(ROOT / "third_party/kindle-dev-kit/sh/kindle-cross-build-lib.sh", kit_lib)
            kit_ordered = fixture / "third_party/kindle-dev-kit/linker/build-ordered.sh"
            kit_ordered.parent.mkdir(parents=True)
            shutil.copyfile(ROOT / "third_party/kindle-dev-kit/linker/build-ordered.sh", kit_ordered)
            headers = fixture / "X11"
            headers.mkdir()
            for header in ("Xlib.h", "Xutil.h"):
                (headers / header).touch()
            cargo = fixture / "cargo"
            cargo.write_text('#!/bin/sh\nprintf "%s\\n" "$@" > "$BUILD_ARGS"\nexit 42\n')
            cargo.chmod(0o755)
            zig = fixture / "zig"
            zig.write_text(
                '#!/bin/sh\n'
                'if [ "${1:-}" = "ar" ] && [ "${2:-}" = "rcs" ] && [ -n "${3:-}" ]; then\n'
                '    : > "$3"\n'
                '    exit 0\n'
                'fi\n'
                'exit 43\n'
            )
            zig.chmod(0o755)
            arguments = fixture / "arguments"
            result = subprocess.run(["sh", build_script], cwd=fixture, env=os.environ | {
                "PATH": f"{fixture}:{os.environ['PATH']}", "BUILD_ARGS": str(arguments),
                "X11_HEADER_ROOT": str(fixture), "CARGO_TARGET_DIR": str(fixture / "target"),
            })
            self.assertEqual(result.returncode, 42)
            subcommand, *flags = arguments.read_text().splitlines()

        self.assertEqual(subcommand, "zigbuild")
        for required in ("--locked", "--no-default-features"):
            self.assertIn(required, flags)
        if "--release" in flags:
            flags.remove("--release")
        else:
            profile_flag = flags.index("--profile")
            self.assertEqual(flags[profile_flag + 1], "release")
            del flags[profile_flag : profile_flag + 2]
        target_flag = flags.index("--target")
        self.assertEqual(flags[target_flag + 1], TARGET)
        flags[target_flag] = "--filter-platform"
        metadata = json.loads(subprocess.check_output(
            ["cargo", "metadata", "--format-version=1", *flags], cwd=ROOT,
        ))
        nodes = {node["id"]: node["features"] for node in metadata["resolve"]["nodes"]}
        for name, expected in (
            (
                "weread",
                {
                    "kindle",
                    "bundled-font-preflight",
                    "startup-orientation-reuse",
                    "startup-orientation-reconcile",
                },
            ),
            (
                "slint-backend-kindle",
                {
                    "static-default-font",
                    "startup-orientation-reuse",
                    "startup-orientation-reconcile",
                },
            ),
        ):
            with self.subTest(package=name):
                package_id, = (entry["id"] for entry in metadata["packages"] if entry["name"] == name)
                self.assertCountEqual(nodes[package_id], expected)


if __name__ == "__main__":
    unittest.main()

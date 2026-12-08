#!/usr/bin/env python3
"""Verify the static C weread-launcher mirror, hot-pages.v1 coalescing, and fallback."""

from __future__ import annotations

import os
from pathlib import Path
import shutil
import stat
import struct
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
LAUNCHER_C = ROOT / "packaging/kindle/weread_launcher.c"
SUPERVISOR_C = ROOT / "packaging/kindle/weread_supervisor.c"
HOT_PAGES_DIR = ROOT / "third_party/kindle-dev-kit/c/hot_pages"
HOT_PAGES_C = HOT_PAGES_DIR / "kindle_hot_pages.c"
KIT_LAUNCHER_DIR = ROOT / "third_party/kindle-dev-kit/c/launcher"
KIT_LAUNCHER_C = KIT_LAUNCHER_DIR / "kindle_launcher.c"
KIT_SUPERVISOR_C = KIT_LAUNCHER_DIR / "kindle_supervisor.c"
KIT_SUPERVISOR_RUNNER_C = KIT_LAUNCHER_DIR / "kindle_supervisor_runner.c"
KIT_IPC_SOCK_C = KIT_LAUNCHER_DIR / "kindle_ipc_sock.c"
KIT_DISPLAY_CTL_C = KIT_LAUNCHER_DIR / "kindle_display_ctl.c"
KIT_COVER_SLEEP_C = KIT_LAUNCHER_DIR / "kindle_cover_sleep.c"
KIT_DBUS_DIR = ROOT / "third_party/kindle-dev-kit/c/dbus_lipc"
KIT_DBUS_C = KIT_DBUS_DIR / "kindle_dbus.c"
KIT_UPSTART_DBUS_C = KIT_DBUS_DIR / "kindle_upstart_dbus.c"
KIT_POWER_OBS_C = KIT_DBUS_DIR / "kindle_power_observer.c"
KIT_NQ_DIR = ROOT / "third_party/kindle-dev-kit/c/native_query"
KIT_NQ_C = KIT_NQ_DIR / "kindle_native_query.c"
KIT_EVDEV_C = KIT_NQ_DIR / "kindle_evdev_probe.c"
KIT_SS_C = KIT_NQ_DIR / "kindle_startup_snapshot.c"


def build_hot_pages(exe_path: Path, extents: list[tuple[int, int]], *, mtime_delta_sec: int = 0) -> bytes:
    st = exe_path.stat()
    header = struct.pack(
        "<8sQqqB3sI",
        b"KHOT0001",
        st.st_size,
        (st.st_mtime_ns // 1_000_000_000) + mtime_delta_sec,
        st.st_mtime_ns % 1_000_000_000,
        0,
        b"\x00\x00\x00",
        len(extents),
    )
    body = b"".join(struct.pack("<QI", off, length) for off, length in extents)
    return header + body


class WereadLauncherTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmp = tempfile.TemporaryDirectory(prefix="weread-launcher-c-test-")
        cls.bin = Path(cls._tmp.name) / "weread-launcher"
        subprocess.run(
            [
                "cc",
                "-std=c11",
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-pthread",
                "-I",
                str(HOT_PAGES_DIR),
                "-I",
                str(KIT_LAUNCHER_DIR),
                "-I",
                str(KIT_DBUS_DIR),
                "-I",
                str(KIT_NQ_DIR),
                str(LAUNCHER_C),
                str(SUPERVISOR_C),
                str(HOT_PAGES_C),
                str(KIT_LAUNCHER_C),
                str(KIT_SUPERVISOR_C),
                str(KIT_SUPERVISOR_RUNNER_C),
                str(KIT_IPC_SOCK_C),
                str(KIT_DISPLAY_CTL_C),
                str(KIT_COVER_SLEEP_C),
                str(KIT_DBUS_C),
                str(KIT_UPSTART_DBUS_C),
                str(KIT_POWER_OBS_C),
                str(KIT_NQ_C),
                str(KIT_EVDEV_C),
                str(KIT_SS_C),
                "-o",
                str(cls.bin),
            ],
            check=True,
        )

    @classmethod
    def tearDownClass(cls) -> None:
        cls._tmp.cleanup()

    def _make_target_elf(self, path: Path, marker: str = "v1") -> None:
        src = path.with_suffix(".c")
        src.write_text(
            '#include <stdio.h>\n'
            'int main(int argc, char **argv) {\n'
            f'    printf("argv0=%s args=%s marker={marker}\\n", argv[0], argc > 1 ? argv[1] : "");\n'
            '    return 0;\n'
            '}\n',
            encoding="utf-8",
        )
        subprocess.run(["cc", "-O2", str(src), "-o", str(path)], check=True)
        src.unlink()
        # Pad past 140 KiB so hot-pages.v1 gap-merge offsets fit inside the ELF file.
        with path.open("ab") as f:
            f.write(b"\x00" * (140 * 1024))
        path.chmod(0o755)

    def test_mirror_copy_warm_hit_update_and_argv0_preservation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            app_dir = root / "app"
            cache_dir = root / "cache"
            data_dir = root / "data"
            app_dir.mkdir()
            data_dir.mkdir()
            target = app_dir / "weread"
            self._make_target_elf(target, "v1")
            trace = root / "trace.log"
            env = os.environ | {"WEREAD_LAUNCHER_TRACE": str(trace)}

            # First run: copies into cache_dir, preserves argv[0] as original target path.
            first = subprocess.run(
                [
                    str(self.bin),
                    "--cache-dir",
                    str(cache_dir),
                    "--data-dir",
                    str(data_dir),
                    "--",
                    str(target),
                    "--kindle",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertIn(f"argv0={target} args=--kindle marker=v1", first.stdout)
            self.assertIn("mirror:copied", trace.read_text().splitlines())
            cached_exe = cache_dir / "weread"
            self.assertTrue(cached_exe.is_file())
            self.assertEqual(cached_exe.stat().st_mtime_ns, target.stat().st_mtime_ns)

            # Second run: warm zero-copy hit.
            trace.unlink()
            second = subprocess.run(
                [
                    str(self.bin),
                    "--cache-dir",
                    str(cache_dir),
                    "--data-dir",
                    str(data_dir),
                    "--",
                    str(target),
                    "--kindle",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertIn("marker=v1", second.stdout)
            self.assertIn("mirror:hit", trace.read_text().splitlines())

            # Update target binary: mtime/size change triggers atomic re-mirror.
            trace.unlink()
            self._make_target_elf(target, "v2-updated")
            os.utime(target, ns=(target.stat().st_atime_ns, target.stat().st_mtime_ns + 5_000_000_000))
            third = subprocess.run(
                [
                    str(self.bin),
                    "--cache-dir",
                    str(cache_dir),
                    "--data-dir",
                    str(data_dir),
                    "--",
                    str(target),
                    "--kindle",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertIn("marker=v2-updated", third.stdout)
            self.assertIn("mirror:copied", trace.read_text().splitlines())

    def test_hot_pages_gap_coalescing_db_preload_and_stale_rejection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            app_dir = root / "app"
            cache_dir = root / "cache"
            data_dir = root / "data"
            (data_dir / "covers").mkdir(parents=True)
            app_dir.mkdir()
            target = app_dir / "weread"
            self._make_target_elf(target, "v1")
            (data_dir / "library.sqlite").write_bytes(b"A" * 16384)
            (data_dir / "covers/cache-index.sqlite3").write_bytes(b"B" * 8192)
            (data_dir / "eink-glyph-cache.bin").write_bytes(b"C" * 4096)

            # Extents: [0, 4096] + [12288, 4096] (8 KiB gap <= 32 KiB -> merged into 16384)
            # plus [81920, 4096] (64 KiB gap > 32 KiB -> separate extent) -> 2 merged extents, 20480 bytes.
            # Shift mtime by +1s to verify FAT32 2-second quantization tolerance.
            (data_dir / "hot-pages.v1").write_bytes(
                build_hot_pages(target, [(0, 4096), (12288, 4096), (81920, 4096)], mtime_delta_sec=1)
            )
            trace = root / "trace.log"
            env = os.environ | {"WEREAD_LAUNCHER_TRACE": str(trace)}

            subprocess.run(
                [
                    str(self.bin),
                    "--cache-dir",
                    str(cache_dir),
                    "--data-dir",
                    str(data_dir),
                    "--",
                    str(target),
                ],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            lines = trace.read_text().splitlines()
            self.assertIn("hot_pages:loaded:2:20480", lines)
            self.assertIn("db_preload:library.sqlite:16384", lines)
            self.assertIn("db_preload:cache-index.sqlite3:8192", lines)
            self.assertIn("db_preload:eink-glyph-cache.bin:4096", lines)

            # Mutate binary mtime -> hot-pages.v1 must be rejected as stale.
            trace.unlink()
            os.utime(target, ns=(target.stat().st_atime_ns, target.stat().st_mtime_ns + 9_000_000_000))
            subprocess.run(
                [
                    str(self.bin),
                    "--cache-dir",
                    str(cache_dir),
                    "--data-dir",
                    str(data_dir),
                    "--",
                    str(target),
                ],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertIn("hot_pages:stale", trace.read_text().splitlines())

    def test_unwritable_cache_dir_falls_back_to_original_executable(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            app_dir = root / "app"
            data_dir = root / "data"
            app_dir.mkdir()
            data_dir.mkdir()
            target = app_dir / "weread"
            self._make_target_elf(target, "fallback")
            # A regular file at cache_dir path forces mirror failure cleanly even as root.
            bad_cache = root / "not-a-dir"
            bad_cache.write_text("file", encoding="utf-8")
            trace = root / "trace.log"
            env = os.environ | {"WEREAD_LAUNCHER_TRACE": str(trace)}

            res = subprocess.run(
                [
                    str(self.bin),
                    "--cache-dir",
                    str(bad_cache),
                    "--data-dir",
                    str(data_dir),
                    "--",
                    str(target),
                ],
                env=env,
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertIn("marker=fallback", res.stdout)
            self.assertIn("mirror:fallback", trace.read_text().splitlines())


if __name__ == "__main__":
    unittest.main()

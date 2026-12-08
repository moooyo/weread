#!/usr/bin/env python3
"""Check the explicit Kindle development archive contract with synthetic files."""

from __future__ import annotations

import base64
import hashlib
import importlib.util
import json
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest
import zipfile


PACKAGE_SCRIPT = Path(__file__).resolve().parents[2] / "scripts/package-development.py"
SPEC = importlib.util.spec_from_file_location("weread_package_development", PACKAGE_SCRIPT)
if SPEC is None or SPEC.loader is None:
    raise ImportError("The development archive module could not be loaded")
PACKAGE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PACKAGE)

APPLICATION = "weread/app/weread"
NATIVE_LAUNCHER = "weread/app/weread-launcher"
FRAME_GUARD = "weread/app/weread-frame-guard"
NATIVE_QUERY = "weread/app/weread-native-query"
LAUNCHER = "documents/weread.sh"
SUPERVISOR = "weread/launch.sh"

BUILD_INPUTS = {
    LAUNCHER: b"#!/bin/sh\n# Synthetic archive fixture; never executed.\n",
    SUPERVISOR: b"#!/bin/sh\n# Synthetic supervisor fixture; never executed.\n",
    APPLICATION: b"\x7fELF synthetic static application\x00\x02",
    NATIVE_LAUNCHER: b"\x7fELF synthetic static native launcher\x00\x01",
    FRAME_GUARD: b"\x7fELF synthetic independent native frame guard\x00\x01",
    NATIVE_QUERY: b"\x7fELF synthetic read-only native query bridge\x00\x01",
    "weread/app/lib/kindle-launcher-lib.sh": b"# Synthetic POSIX launcher helper library.\n",
    "weread/app/README.md": b"# Fixture application\n",
    "weread/app/THIRD_PARTY_NOTICES.md": b"# Fixture dependency notices\n",
    "weread/app/config/device-profile.example": b"scribe\n",
    "weread/app/config/device-allowlist.example": b"# No accepted fixture devices.\n",
    "weread/app/manifest.draft.json": b'{"manifest_version": 2}\n',
}
NOTICE_INPUTS = {
    "weread/app/licenses/backend/LICENSE-MIT": b"Synthetic dependency notice.\n",
    "weread/app/licenses/fonts/OFL.txt": b"Synthetic font notice.\n",
    "weread/app/licenses/zip/LICENSE": b"Synthetic ZIP dependency notice.\n",
    "weread/app/licenses/zip/UPSTREAM_REVISION": b"Synthetic pinned ZIP source.\n",
    "weread/app/licenses/zip/PATCHES.md": b"# Synthetic metadata-budget patch\n",
}


class DevelopmentArchiveTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory(prefix="weread-package-test-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.staged = self.root / "staged"
        self.output = self.root / "output/weread-development.zip"
        for name, payload in (BUILD_INPUTS | NOTICE_INPUTS).items():
            self.write_staged(name, payload)

    def write_staged(self, name: str, payload: bytes) -> None:
        path = self.staged / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(payload)

    def test_missing_application_refuses_before_creating_archive(self) -> None:
        (self.staged / APPLICATION).unlink()

        with self.assertRaisesRegex(ValueError, "weread/app/weread"):
            PACKAGE.archive(self.staged, self.output)

        self.assertFalse(self.output.exists())
        self.assertFalse(self.output.with_suffix(".sha256").exists())

    def test_application_payload_permissions_and_checksums_survive_archiving(self) -> None:
        checksums = PACKAGE.archive(self.staged, self.output)

        with zipfile.ZipFile(self.output) as archive:
            self.assertEqual(archive.read(APPLICATION), BUILD_INPUTS[APPLICATION])
            self.assertEqual(archive.read(NATIVE_LAUNCHER), BUILD_INPUTS[NATIVE_LAUNCHER])
            self.assertEqual(archive.read(LAUNCHER), BUILD_INPUTS[LAUNCHER])
            self.assertEqual(archive.read(SUPERVISOR), BUILD_INPUTS[SUPERVISOR])
            self.assertEqual(archive.read(FRAME_GUARD), BUILD_INPUTS[FRAME_GUARD])
            self.assertEqual(archive.read(NATIVE_QUERY), BUILD_INPUTS[NATIVE_QUERY])
            for name in (APPLICATION, NATIVE_LAUNCHER, FRAME_GUARD, NATIVE_QUERY, LAUNCHER, SUPERVISOR):
                with self.subTest(executable=name):
                    information = archive.getinfo(name)
                    archived_mode = information.external_attr >> 16
                    self.assertEqual(information.create_system, 3)
                    self.assertTrue(stat.S_ISREG(archived_mode))
                    self.assertEqual(stat.S_IMODE(archived_mode), 0o755)

            application_digest = hashlib.sha256(archive.read(APPLICATION)).hexdigest()

        self.assertEqual(checksums[APPLICATION], application_digest)
        self.assertEqual(
            checksums[APPLICATION], hashlib.sha256(BUILD_INPUTS[APPLICATION]).hexdigest()
        )
        self.assertEqual(
            checksums[NATIVE_LAUNCHER], hashlib.sha256(BUILD_INPUTS[NATIVE_LAUNCHER]).hexdigest()
        )
        self.assertEqual(
            checksums[FRAME_GUARD], hashlib.sha256(BUILD_INPUTS[FRAME_GUARD]).hexdigest()
        )
        self.assertEqual(checksums[NATIVE_QUERY], hashlib.sha256(BUILD_INPUTS[NATIVE_QUERY]).hexdigest())
        self.assertEqual(
            checksums[self.output.name], hashlib.sha256(self.output.read_bytes()).hexdigest()
        )
        sidecar = {}
        for line in self.output.with_suffix(".sha256").read_text(encoding="utf-8").splitlines():
            digest, separator, name = line.partition("  ")
            self.assertEqual(separator, "  ")
            sidecar[name] = digest
        self.assertEqual(set(sidecar), {APPLICATION, NATIVE_LAUNCHER, FRAME_GUARD, NATIVE_QUERY, self.output.name})
        self.assertEqual(sidecar[APPLICATION], checksums[APPLICATION])
        self.assertEqual(sidecar[NATIVE_LAUNCHER], checksums[NATIVE_LAUNCHER])
        self.assertEqual(sidecar[FRAME_GUARD], checksums[FRAME_GUARD])
        self.assertEqual(sidecar[NATIVE_QUERY], checksums[NATIVE_QUERY])
        self.assertEqual(sidecar[self.output.name], checksums[self.output.name])

    def test_missing_native_launcher_refuses_before_creating_archive(self) -> None:
        (self.staged / NATIVE_LAUNCHER).unlink()
        with self.assertRaisesRegex(ValueError, "weread/app/weread-launcher"):
            PACKAGE.archive(self.staged, self.output)
        self.assertFalse(self.output.exists())
        self.assertFalse(self.output.with_suffix(".sha256").exists())

    def test_missing_frame_guard_refuses_before_creating_archive(self) -> None:
        (self.staged / FRAME_GUARD).unlink()
        with self.assertRaisesRegex(ValueError, "weread/app/weread-frame-guard"):
            PACKAGE.archive(self.staged, self.output)
        self.assertFalse(self.output.exists())
        self.assertFalse(self.output.with_suffix(".sha256").exists())

    def test_missing_supervisor_refuses_before_creating_archive(self) -> None:
        (self.staged / SUPERVISOR).unlink()
        with self.assertRaisesRegex(ValueError, "weread/launch.sh"):
            PACKAGE.archive(self.staged, self.output)
        self.assertFalse(self.output.exists())

    def test_document_preserves_the_accepted_embedded_cover_and_title(self) -> None:
        root = PACKAGE_SCRIPT.parents[1]
        source = (root / "packaging/kindle/document-launcher.sh").read_bytes()
        self.assertNotIn(b"\r", source)
        lines = source.decode("utf-8").splitlines()
        self.assertEqual(lines[:2], ["#!/bin/sh", "# Name: WeRead for Kindle"])
        icons = [line for line in lines if line.startswith("# Icon: ")]
        self.assertEqual(icons, [lines[2]])
        prefix = "# Icon: data:image/png;base64,"
        self.assertTrue(icons[0].startswith(prefix))
        self.assertEqual(base64.b64decode(icons[0][len(prefix):], validate=True),
                         (root / "assets/branding/weread-cover-thumbnail.png").read_bytes())

    def test_packaged_library_opt_in_preserves_the_icon_and_default_fbink(self) -> None:
        repo = PACKAGE_SCRIPT.parents[1]
        document = (repo / "packaging/kindle/document-launcher.sh").read_bytes()
        self.write_staged(LAUNCHER, document)
        PACKAGE.archive(self.staged, self.output)
        with zipfile.ZipFile(self.output) as archive:
            self.assertEqual([name for name in archive.namelist() if name.startswith("documents/")],
                             ["documents/weread.sh"])
            packaged = archive.read(LAUNCHER)
        self.assertLessEqual(len(packaged), 65536)
        lines = packaged.splitlines()
        icon = (repo / "assets/branding/weread-cover-thumbnail.png").read_bytes()
        self.assertEqual(lines[2], b"# Icon: data:image/png;base64," + base64.b64encode(icon))
        self.assertEqual(lines[3], b"# WeReadCatalogAccess: deferred-v1")
        self.assertEqual(sum(line.startswith(b"# WeReadCatalogAccess:") for line in lines), 1)
        self.assertFalse(any(line.startswith((b"# DontUseFBInk", b"# UseHooks")) for line in lines[:6]))

    def test_comparison_changes_only_the_equal_length_fourth_line_and_pins_its_inputs(self) -> None:
        repo = PACKAGE_SCRIPT.parents[1]
        document = (repo / "packaging/kindle/document-launcher.sh").read_bytes()
        self.write_staged(LAUNCHER, document)
        checksums = PACKAGE.archive(self.staged, self.output)
        output = self.root / "pair"
        command = [sys.executable, str(repo / "scripts/prepare-catalog-entry-comparison.py"),
                   "--package", str(self.output), "--output", str(output), "--package-sha256"]
        bad = subprocess.run([*command, "0" * 64], capture_output=True, timeout=5)
        self.assertNotEqual(bad.returncode, 0)
        self.assertFalse(output.exists())
        result = subprocess.run([*command, checksums[self.output.name]], capture_output=True, timeout=5)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((output / "candidate" / LAUNCHER).read_bytes(), document)
        control = (output / "control" / LAUNCHER).read_bytes()
        self.assertEqual(len(control), len(document))
        self.assertNotIn(b"# WeReadCatalogAccess:", control)
        self.assertEqual([i for i, (a, b) in enumerate(zip(control.splitlines(), document.splitlines()), 1)
                          if a != b], [4])
        manifest = json.loads((output / "comparison-inputs.json").read_bytes())
        self.assertEqual(manifest["common_files_sha256"], {
            name: hashlib.sha256(BUILD_INPUTS[name]).hexdigest()
            for name in (SUPERVISOR, APPLICATION, FRAME_GUARD, NATIVE_QUERY)})
        self.assertEqual(manifest["documents_sha256"], {
            "control": hashlib.sha256(control).hexdigest(), "candidate": hashlib.sha256(document).hexdigest()})

    def test_document_selects_library_lifetime_and_forwards_explicit_diagnostics(self) -> None:
        document = PACKAGE_SCRIPT.parents[1] / "packaging/kindle/document-launcher.sh"
        home = self.root / "entry-home"
        home.mkdir()
        (home / "launch.sh").write_text('#!/bin/sh\nprintf "%s\\n" "$@"\nexit 7\n')
        for arguments, expected in (([], "--library\n"),
                                    (["--detached", "--managed-logs"], "--detached\n--managed-logs\n")):
            with self.subTest(arguments=arguments):
                result = subprocess.run(["sh", str(document), *arguments],
                                        env={"WEREAD_HOME": str(home), "PATH": "/usr/bin:/bin"},
                                        text=True, capture_output=True, timeout=5)
                self.assertEqual(result.returncode, 7, result.stderr)
                self.assertEqual(result.stdout, expected)

    def test_missing_native_query_refuses_before_creating_archive(self) -> None:
        (self.staged / NATIVE_QUERY).unlink()
        with self.assertRaisesRegex(ValueError, "weread/app/weread-native-query"):
            PACKAGE.archive(self.staged, self.output)
        self.assertFalse(self.output.exists())
        self.assertFalse(self.output.with_suffix(".sha256").exists())

    def test_runtime_private_and_unlisted_files_never_enter_archive(self) -> None:
        excluded = (
            "weread/data/account.json",
            "weread/data/demo/library.sqlite",
            "weread/app/runtime/private-record.json",
            "weread/app/operator-notes.md",
            "weread/app/unused-platform-helper",
            "weread/app/liblipc.so",
            "documents/extra-diagnostic.txt",
            "research/firmware/private.bin",
            "private/session.bin",
        )
        for name in excluded:
            self.write_staged(name, b"Synthetic excluded fixture; no real user data.\n")

        PACKAGE.archive(self.staged, self.output)

        with zipfile.ZipFile(self.output) as archive:
            names = set(archive.namelist())
        self.assertEqual(names, set(BUILD_INPUTS) | set(NOTICE_INPUTS))
        for name in excluded:
            with self.subTest(excluded=name):
                self.assertNotIn(name, names)
        self.assertFalse(self.output.with_suffix(".byte-verification.json").exists())

    def test_byte_verified_flag_emits_per_member_crc_receipt_without_extra_hashes(self) -> None:
        result = subprocess.run(
            [
                sys.executable,
                str(PACKAGE_SCRIPT),
                "--staged",
                str(self.staged),
                "--output",
                str(self.output),
                "--byte-verified",
            ],
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        receipt_path = self.output.with_suffix(".byte-verification.json")
        self.assertTrue(receipt_path.is_file())
        receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
        expected = BUILD_INPUTS | NOTICE_INPUTS
        self.assertEqual(receipt["artifact"], self.output.name)
        self.assertIs(receipt["byte_verified"], True)
        self.assertEqual(receipt["member_count"], len(expected))
        members = receipt["members"]
        self.assertEqual([entry["path"] for entry in members], sorted(expected))
        with zipfile.ZipFile(self.output, "r") as archive:
            for entry in members:
                self.assertEqual(set(entry), {"path", "bytes", "crc32"})
                info = archive.getinfo(entry["path"])
                self.assertEqual(entry["bytes"], len(expected[entry["path"]]))
                self.assertEqual(entry["crc32"], f"{info.CRC:08x}")

    def test_verify_archive_bytes_rejects_member_mismatch_and_drift(self) -> None:
        PACKAGE.archive(self.staged, self.output, byte_verified=True)
        expected_names = sorted(BUILD_INPUTS | NOTICE_INPUTS)
        with self.assertRaisesRegex(ValueError, "member list"):
            PACKAGE.verify_archive_bytes(self.staged, self.output, expected_names[:-1])
        # Mutate a staged file after archiving and ensure byte-for-byte check catches it.
        (self.staged / APPLICATION).write_bytes(BUILD_INPUTS[APPLICATION] + b"\xff")
        with self.assertRaisesRegex(ValueError, "Byte-for-byte mismatch"):
            PACKAGE.verify_archive_bytes(self.staged, self.output, expected_names)


if __name__ == "__main__":
    unittest.main()

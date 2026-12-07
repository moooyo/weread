#!/usr/bin/env python3
"""Unit tests for scripts/check-repo-invariants.py."""

from __future__ import annotations

import base64
import importlib.util
from pathlib import Path
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT_PATH = REPO_ROOT / "scripts/check-repo-invariants.py"

spec = importlib.util.spec_from_file_location("check_repo_invariants", SCRIPT_PATH)
assert spec is not None and spec.loader is not None
invariants = importlib.util.module_from_spec(spec)
spec.loader.exec_module(invariants)


def write_file(root: Path, rel: str, content: bytes | str) -> None:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    if isinstance(content, bytes):
        path.write_bytes(content)
    else:
        path.write_text(content, encoding="utf-8")


def create_minimal_valid_repo(root: Path) -> None:
    png_bytes = b"\x89PNG\r\n\x1a\nfixture"
    b64 = base64.b64encode(png_bytes).decode("ascii")
    write_file(root, "Cargo.toml", '[package]\nname = "weread"\nversion = "0.2.0"\n')
    write_file(root, "ui/crate/Cargo.toml", '[package]\nname = "weread-ui"\n[dependencies]\nslint = "=1.17.1"\n')
    write_file(root, "src/domain.rs", "/// Domain models.\npub struct Book;\n")
    write_file(
        root,
        "src/store.rs",
        "use rusqlite::Connection;\nfn init(version: i64) { assert!(version == 0); let _ = \"user_version\"; }\n",
    )
    write_file(root, "src/reader.rs", "pub struct Reader;\n")
    write_file(root, "src/article.rs", "pub struct Article;\n")
    write_file(root, "src/preferences.rs", "pub struct Preferences;\n")
    write_file(root, "src/platform/mod.rs", "pub struct Platform;\n")
    write_file(root, "src/source/mod.rs", "use reqwest::Client;\npub struct Source(Client);\n")
    write_file(root, "assets/branding/weread-cover-thumbnail.png", png_bytes)
    write_file(
        root,
        "packaging/kindle/document-launcher.sh",
        f"#!/bin/sh\n# Name: WeRead\n# Icon: data:image/png;base64,{b64}\nexec /mnt/us/weread/launch.sh\n",
    )


class RepoInvariantsTest(unittest.TestCase):
    def test_real_repository_passes(self) -> None:
        errors = invariants.run_all_checks(REPO_ROOT)
        self.assertEqual(errors, [])

    def test_minimal_valid_fixture_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            create_minimal_valid_repo(root)
            self.assertEqual(invariants.run_all_checks(root), [])

    def test_detects_architecture_boundary_violation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            create_minimal_valid_repo(root)
            write_file(root, "src/domain.rs", "use reqwest::Client;\npub struct Book(Client);\n")
            errors = invariants.check_architecture_boundaries(root)
            self.assertTrue(any("src/domain.rs" in err for err in errors))

    def test_detects_ui_crate_forbidden_dependency(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            create_minimal_valid_repo(root)
            write_file(root, "ui/crate/Cargo.toml", "[dependencies]\nreqwest = \"0.12\"\n")
            errors = invariants.check_architecture_boundaries(root)
            self.assertTrue(any("ui/crate/Cargo.toml" in err for err in errors))

    def test_detects_serde_alias_and_alter_table(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            create_minimal_valid_repo(root)
            write_file(
                root,
                "src/preferences.rs",
                '#[derive(serde::Deserialize)]\nstruct P { #[serde(alias = "old")] x: u32 }\n',
            )
            write_file(
                root,
                "src/store.rs",
                'fn init(version: i64) { let _ = (version == 0, "user_version", "ALTER TABLE books ADD x"); }\n',
            )
            errors = invariants.check_persistence_invariants(root)
            self.assertTrue(any("serde alias" in err for err in errors))
            self.assertTrue(any("ALTER TABLE" in err for err in errors))

    def test_detects_forbidden_dependency_and_license(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            create_minimal_valid_repo(root)
            write_file(
                root,
                "Cargo.toml",
                '[package]\nlicense = "MIT"\n[dependencies]\naws-sdk-s3 = "1"\nfoo = { git = "https://example.com/a" }\n',
            )
            errors = invariants.check_dependency_and_license_policy(root)
            self.assertTrue(any("aws-sdk-s3" in err for err in errors))
            self.assertTrue(any("git dependencies" in err for err in errors))
            self.assertTrue(any("license" in err for err in errors))

    def test_detects_hygiene_and_non_english_doc(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            create_minimal_valid_repo(root)
            write_file(root, "leak.sqlite", b"data")
            write_file(root, "src/domain.rs", "/// 中文文档注释\npub struct Book;\n")
            write_file(root, "NOTES.md", "# 说明\n")
            tracked = invariants.list_tracked_files(root)
            hygiene_errors = invariants.check_repository_hygiene(root, tracked)
            doc_errors = invariants.check_english_docs_and_doc_comments(root, tracked)
            self.assertTrue(any("leak.sqlite" in err for err in hygiene_errors))
            self.assertTrue(any("NOTES.md" in err for err in doc_errors))
            self.assertTrue(any("src/domain.rs" in err for err in doc_errors))

    def test_detects_mismatched_launcher_icon(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            create_minimal_valid_repo(root)
            write_file(root, "assets/branding/weread-cover-thumbnail.png", b"\x89PNG\r\n\x1a\ndifferent")
            errors = invariants.check_launcher_icon_contract(root)
            self.assertTrue(any("do not match" in err for err in errors))


if __name__ == "__main__":
    unittest.main()

#!/usr/bin/env python3
"""Enforce mechanically verifiable architecture, persistence, packaging, and hygiene invariants."""

from __future__ import annotations

import base64
import importlib.util
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]

# Module-level architecture boundaries (production code only; #[cfg(test)] stripped).
LAYER_FORBIDDEN_IMPORTS: dict[str, tuple[str, ...]] = {
    "src/domain.rs": (
        r"\breqwest\b",
        r"\brusqlite\b",
        r"\bslint\b",
        r"\bcrate::platform\b",
        r"\bcrate::source\b",
        r"\bcrate::store\b",
        r"\bcrate::app\b",
        r"\bslint_backend_kindle\b",
        r"\bkindle_hw\b",
    ),
    "src/store.rs": (
        r"\breqwest\b",
        r"\bslint\b",
        r"\bcrate::platform\b",
        r"\bcrate::source\b",
        r"\bcrate::app\b",
        r"\bslint_backend_kindle\b",
        r"\bkindle_hw\b(?!::sqlite_pragma\b)",
    ),
    "src/reader.rs": (
        r"\breqwest\b",
        r"\brusqlite\b",
        r"\bslint\b",
        r"\bcrate::platform\b",
        r"\bcrate::source\b",
        r"\bcrate::store\b",
    ),
    "src/article.rs": (
        r"\breqwest\b",
        r"\brusqlite\b",
        r"\bslint\b",
        r"\bcrate::platform\b",
        r"\bcrate::source\b",
        r"\bcrate::store\b",
    ),
    "src/preferences.rs": (
        r"\breqwest\b",
        r"\brusqlite\b",
        r"\bslint\b",
        r"\bcrate::platform\b",
        r"\bcrate::source\b",
        r"\bcrate::store\b",
    ),
}

DIR_FORBIDDEN_IMPORTS: dict[str, tuple[str, ...]] = {
    "src/platform": (
        r"\breqwest\b",
        r"\brusqlite\b",
        r"\bcrate::source\b",
        r"\bcrate::store\b",
    ),
    "src/source": (
        r"\brusqlite\b",
        r"\bslint\b",
        r"\bcrate::platform\b",
        r"\bcrate::store\b",
        r"\bcrate::app\b",
    ),
}

UI_FORBIDDEN_CRATES = (
    "reqwest",
    "rusqlite",
    "slint-backend-kindle",
    "kindle-hw",
    "tokio",
)

ROOT_FORBIDDEN_CRATES = (
    "aws-sdk-s3",
    "rusoto",
    "object_store",
    "axum",
    "actix-web",
    "rocket",
    "sqlx",
    "diesel",
    "tokio-postgres",
    "postgres",
    "koreader",
    "jobman",
)

FORBIDDEN_EXTENSIONS = (
    ".sqlite",
    ".sqlite3",
    ".db",
    ".epub",
    ".mobi",
    ".azw3",
    ".pem",
    ".key",
    ".p12",
    ".pfx",
    ".tar.gz",
    ".tgz",
    ".zip",
)

BINARY_EXTENSIONS = {
    ".png",
    ".jpg",
    ".jpeg",
    ".webp",
    ".gif",
    ".ico",
    ".ttf",
    ".otf",
    ".woff",
    ".woff2",
    ".gz",
    ".bin",
    ".tsv",
}

SECRET_PATTERNS = (
    ("session cookie", re.compile(r"\bwr_skey=[A-Za-z0-9_%-]{8,}")),
    ("private key", re.compile(r"BEGIN (?:RSA|EC|OPENSSH|DSA|PRIVATE) KEY")),
)

CJK_RE = re.compile(r"[一-鿿]")
INLINE_CODE_RE = re.compile(r"`[^`\n]+`")


def strip_rust_tests(text: str) -> str:
    """Return Rust source before the inline #[cfg(test)] mod tests block."""
    match = re.search(r"(?m)^\s*#\[cfg\(test\)\]\s*\n\s*mod\s+tests\b", text)
    return text[: match.start()] if match else text


def strip_rust_comments(text: str) -> str:
    """Remove // line comments and /* ... */ block comments for import checks."""
    text = re.sub(r"/\*.*?\*/", "", text, flags=re.DOTALL)
    text = re.sub(r"//[^\n]*", "", text)
    return text


def list_tracked_files(repo_root: Path) -> list[str]:
    result = subprocess.run(
        ["git", "-C", str(repo_root), "ls-files"],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode == 0 and result.stdout.strip():
        return [line for line in result.stdout.splitlines() if line]
    # Fallback for copied verification trees without .git metadata.
    tracked: list[str] = []
    skip = {".git", "target", "dist", "node_modules", "__pycache__"}
    for path in repo_root.rglob("*"):
        if not path.is_file():
            continue
        rel_parts = path.relative_to(repo_root).parts
        if any(part in skip for part in rel_parts):
            continue
        tracked.append(str(path.relative_to(repo_root)))
    return sorted(tracked)


def check_architecture_boundaries(repo_root: Path) -> list[str]:
    errors: list[str] = []
    for rel, patterns in LAYER_FORBIDDEN_IMPORTS.items():
        path = repo_root / rel
        if not path.is_file():
            errors.append(f"missing expected module: {rel}")
            continue
        prod = strip_rust_comments(strip_rust_tests(path.read_text(encoding="utf-8")))
        for pat in patterns:
            if re.search(pat, prod):
                errors.append(f"architecture boundary violation in {rel}: matched {pat}")

    for rel_dir, patterns in DIR_FORBIDDEN_IMPORTS.items():
        directory = repo_root / rel_dir
        if not directory.is_dir():
            errors.append(f"missing expected module directory: {rel_dir}")
            continue
        for path in sorted(directory.rglob("*.rs")):
            if path.name.endswith("_tests.rs") or path.name.endswith("_test.rs"):
                continue
            rel = str(path.relative_to(repo_root))
            prod = strip_rust_comments(strip_rust_tests(path.read_text(encoding="utf-8")))
            for pat in patterns:
                if re.search(pat, prod):
                    errors.append(f"architecture boundary violation in {rel}: matched {pat}")

    ui_cargo = repo_root / "ui/crate/Cargo.toml"
    if ui_cargo.is_file():
        ui_text = ui_cargo.read_text(encoding="utf-8")
        for crate in UI_FORBIDDEN_CRATES:
            if re.search(rf"(?m)^\s*{re.escape(crate)}\s*=", ui_text):
                errors.append(f"ui/crate/Cargo.toml must not depend on {crate}")
    else:
        errors.append("missing ui/crate/Cargo.toml")

    return errors


def check_persistence_invariants(repo_root: Path) -> list[str]:
    errors: list[str] = []
    src_dir = repo_root / "src"
    for path in sorted(src_dir.rglob("*.rs")):
        if path.name.endswith("_tests.rs") or path.name.endswith("_test.rs"):
            continue
        rel = str(path.relative_to(repo_root))
        prod = strip_rust_tests(path.read_text(encoding="utf-8"))
        if re.search(r"#\[serde\([^)]*\balias\s*=", prod):
            errors.append(f"pre-release persistence violation in {rel}: serde alias is forbidden")
        if re.search(r"\bALTER\s+TABLE\b", prod, flags=re.IGNORECASE):
            errors.append(f"pre-release persistence violation in {rel}: ALTER TABLE migration is forbidden")

    store_path = repo_root / "src/store.rs"
    if store_path.is_file():
        store_prod = strip_rust_tests(store_path.read_text(encoding="utf-8"))
        if "user_version" not in store_prod or "version == 0" not in store_prod:
            errors.append("src/store.rs must reject non-zero PRAGMA user_version databases")
    else:
        errors.append("missing src/store.rs")

    return errors


def check_dependency_and_license_policy(repo_root: Path) -> list[str]:
    errors: list[str] = []
    cargo_path = repo_root / "Cargo.toml"
    if not cargo_path.is_file():
        return ["missing Cargo.toml"]
    text = cargo_path.read_text(encoding="utf-8")

    for crate in ROOT_FORBIDDEN_CRATES:
        if re.search(rf"(?m)^\s*{re.escape(crate)}\s*=", text):
            errors.append(f"Cargo.toml contains forbidden out-of-scope dependency: {crate}")

    if re.search(r"\bgit\s*=", text):
        errors.append("Cargo.toml must not contain unpinned git dependencies")

    if re.search(r"(?m)^\s*license(?:-file)?\s*=", text):
        errors.append("Cargo.toml must not declare a project license without an explicit release decision")

    for name in ("LICENSE", "LICENSE.md", "LICENSE.txt"):
        if (repo_root / name).exists():
            errors.append(f"root {name} must not be added without an explicit license decision")

    return errors


def check_repository_hygiene(repo_root: Path, tracked: list[str]) -> list[str]:
    errors: list[str] = []
    for rel in tracked:
        lower = rel.lower()
        if lower.endswith(FORBIDDEN_EXTENSIONS):
            errors.append(f"forbidden tracked artifact: {rel}")
            continue
        if rel.startswith(("vendor/", "third_party/", "assets/")) or "test" in lower:
            continue
        path = repo_root / rel
        if not path.is_file() or path.suffix.lower() in BINARY_EXTENSIONS:
            continue
        text = path.read_text(encoding="utf-8", errors="replace")
        if path.suffix == ".rs":
            text = strip_rust_tests(text)
        for label, pattern in SECRET_PATTERNS:
            if pattern.search(text):
                errors.append(f"potential {label} detected in {rel}")
    return errors


def check_english_docs_and_doc_comments(repo_root: Path, tracked: list[str]) -> list[str]:
    errors: list[str] = []
    for rel in tracked:
        if rel.startswith(("vendor/", "third_party/")):
            continue
        path = repo_root / rel
        if not path.is_file():
            continue
        if rel.endswith(".md"):
            text = path.read_text(encoding="utf-8", errors="replace")
            scrubbed = INLINE_CODE_RE.sub("", text)
            if CJK_RE.search(scrubbed):
                errors.append(f"non-English CJK prose found in documentation: {rel}")
        elif rel.startswith("src/") and rel.endswith(".rs"):
            for lineno, line in enumerate(
                path.read_text(encoding="utf-8", errors="replace").splitlines(), 1
            ):
                stripped = line.lstrip()
                if (stripped.startswith("///") or stripped.startswith("//!")) and CJK_RE.search(
                    INLINE_CODE_RE.sub("", stripped)
                ):
                    errors.append(f"non-English CJK prose in Rust doc comment: {rel}:{lineno}")
    return errors


def check_launcher_icon_contract(repo_root: Path) -> list[str]:
    errors: list[str] = []
    launcher = repo_root / "packaging/kindle/document-launcher.sh"
    thumb = repo_root / "assets/branding/weread-cover-thumbnail.png"
    if not launcher.is_file():
        return ["missing packaging/kindle/document-launcher.sh"]
    if not thumb.is_file():
        return ["missing assets/branding/weread-cover-thumbnail.png"]

    raw = launcher.read_bytes()
    if b"\r" in raw:
        errors.append("packaging/kindle/document-launcher.sh must use LF line endings only")

    lines = raw.decode("utf-8").splitlines()
    icon_lines = [line for line in lines[:6] if line.startswith("# Icon: data:image/png;base64,")]
    if len(icon_lines) != 1:
        errors.append(
            "packaging/kindle/document-launcher.sh must contain exactly one unwrapped "
            "'# Icon: data:image/png;base64,...' header within lines 1..6"
        )
        return errors

    encoded = icon_lines[0].split(",", 1)[1]
    try:
        decoded = base64.b64decode(encoded, validate=True)
    except Exception as exc:
        errors.append(f"invalid base64 in launcher Icon header: {exc}")
        return errors

    if decoded != thumb.read_bytes():
        errors.append(
            "launcher '# Icon:' PNG bytes do not match assets/branding/weread-cover-thumbnail.png"
        )
    return errors


def check_kindle_dev_kit_repo_lint(repo_root: Path) -> list[str]:
    kdk_root = repo_root / "third_party/kindle-dev-kit"
    if not kdk_root.is_dir():
        return []
    lint_path = kdk_root / "tools/repo_lint.py"
    if not lint_path.is_file():
        return ["missing third_party/kindle-dev-kit/tools/repo_lint.py"]
    spec = importlib.util.spec_from_file_location("kdk_repo_lint", lint_path)
    if spec is None or spec.loader is None:
        return [f"unable to load {lint_path}"]
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return [f"kindle-dev-kit: {err}" for err in module.run_all_checks(kdk_root)]


def run_all_checks(repo_root: Path) -> list[str]:
    tracked = list_tracked_files(repo_root)
    errors: list[str] = []
    errors.extend(check_architecture_boundaries(repo_root))
    errors.extend(check_persistence_invariants(repo_root))
    errors.extend(check_dependency_and_license_policy(repo_root))
    errors.extend(check_repository_hygiene(repo_root, tracked))
    errors.extend(check_english_docs_and_doc_comments(repo_root, tracked))
    errors.extend(check_launcher_icon_contract(repo_root))
    errors.extend(check_kindle_dev_kit_repo_lint(repo_root))
    return errors


def main(argv: list[str] | None = None) -> int:
    args = argv if argv is not None else sys.argv[1:]
    repo_root = Path(args[0]).resolve() if args else ROOT
    errors = run_all_checks(repo_root)
    if errors:
        for err in errors:
            print(f"INVARIANT VIOLATION: {err}", file=sys.stderr)
        return 1
    print("All repository invariants passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

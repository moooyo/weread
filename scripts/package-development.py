#!/usr/bin/env python3
"""Archive only explicit build outputs and notices; never runtime user data."""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import stat
import zipfile


REQUIRED = (
    "documents/weread.sh",
    "weread/launch.sh",
    "weread/app/weread",
    "weread/app/weread-frame-guard",
    "weread/app/weread-native-query",
    "weread/app/README.md",
    "weread/app/THIRD_PARTY_NOTICES.md",
    "weread/app/config/device-profile.example",
    "weread/app/config/device-allowlist.example",
    "weread/app/manifest.draft.json",
)

OPTIONAL_EXECUTABLES = (
    "weread/app/weread-launcher",
)

EXECUTABLE_INPUTS = frozenset((
    "documents/weread.sh",
    "weread/launch.sh",
    "weread/app/weread",
    "weread/app/weread-launcher",
    "weread/app/weread-frame-guard",
    "weread/app/weread-native-query",
))


def verify_archive_bytes(staged: Path, output: Path, expected_names: list[str]) -> list[dict[str, object]]:
    verified_members: list[dict[str, object]] = []
    with zipfile.ZipFile(output, "r") as result:
        actual_names = result.namelist()
        if actual_names != expected_names:
            raise ValueError("Archive member list differs from staging inventory")
        bad = result.testzip()
        if bad is not None:
            raise ValueError(f"Archive CRC verification failed on member: {bad}")
        for name in expected_names:
            info = result.getinfo(name)
            archived = result.read(name)
            staged_bytes = (staged / name).read_bytes()
            if archived != staged_bytes:
                raise ValueError(f"Byte-for-byte mismatch between staging and archive for {name}")
            verified_members.append({
                "path": name,
                "bytes": len(archived),
                "crc32": f"{info.CRC:08x}",
            })
    return verified_members


def archive(staged: Path, output: Path, *, byte_verified: bool = False) -> dict[str, str]:
    staged = staged.resolve(strict=True)
    paths = [staged / name for name in REQUIRED]
    required_paths = set(paths)
    for path in paths:
        if not path.is_file():
            name = path.relative_to(staged).as_posix()
            raise ValueError(f"Missing required staged build input: {name}")
    for name in OPTIONAL_EXECUTABLES:
        opt = staged / name
        if opt.is_file():
            paths.append(opt)
            required_paths.add(opt)
    notices = staged / "weread/app/licenses"
    if not notices.is_dir():
        raise ValueError("The staged dependency notices are missing")
    paths.extend(path for path in notices.rglob("*") if path.is_file())
    for path in paths:
        if not path.is_file() or path.is_symlink() or not path.resolve().is_relative_to(staged):
            raise ValueError(f"Invalid staged build input: {path.name}")
        if path not in required_paths and path.suffix not in (".txt", ".md", ".json") and path.name not in ("LICENSE", "LICENSE-MIT", "LICENSE-APACHE", "NOTICE", "UPSTREAM_REVISION"):
            raise ValueError(f"Unexpected dependency notice file: {path.name}")
    output.parent.mkdir(parents=True, exist_ok=True)
    expected_names: list[str] = []
    with zipfile.ZipFile(output, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as result:
        for path in sorted(set(paths)):
            name = path.relative_to(staged).as_posix()
            expected_names.append(name)
            info = zipfile.ZipInfo.from_file(path, arcname=name)
            info.create_system = 3
            mode = 0o755 if name in EXECUTABLE_INPUTS else 0o644
            info.external_attr = (stat.S_IFREG | mode) << 16
            info.compress_type = zipfile.ZIP_DEFLATED
            result.writestr(info, path.read_bytes())
    if byte_verified:
        verified_members = verify_archive_bytes(staged, output, expected_names)
        receipt_path = output.with_suffix(".byte-verification.json")
        receipt_path.write_text(
            json.dumps(
                {
                    "artifact": output.name,
                    "member_count": len(verified_members),
                    "byte_verified": True,
                    "members": verified_members,
                },
                indent=2,
            ) + "\n",
            encoding="utf-8",
        )
    checksums = {
        output.name: hashlib.sha256(output.read_bytes()).hexdigest(),
        "weread/app/weread": hashlib.sha256((staged / "weread/app/weread").read_bytes()).hexdigest(),
        "weread/app/weread-frame-guard": hashlib.sha256((staged / "weread/app/weread-frame-guard").read_bytes()).hexdigest(),
        "weread/app/weread-native-query": hashlib.sha256((staged / "weread/app/weread-native-query").read_bytes()).hexdigest(),
    }
    if (staged / "weread/app/weread-launcher").is_file():
        checksums["weread/app/weread-launcher"] = hashlib.sha256(
            (staged / "weread/app/weread-launcher").read_bytes()
        ).hexdigest()
    output.with_suffix(".sha256").write_text(
        "".join(f"{checksum}  {name}\n" for name, checksum in checksums.items()),
        encoding="utf-8",
    )
    return checksums


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--staged", type=Path, default=Path("dist/kindle"))
    parser.add_argument("--output", type=Path, default=Path("dist/weread-kindle-0.2.0-dev.zip"))
    parser.add_argument(
        "--byte-verified",
        action="store_true",
        help="Reopen the generated archive, verify every member byte-for-byte against staging, and emit a .byte-verification.json receipt",
    )
    arguments = parser.parse_args()
    checksums = archive(arguments.staged, arguments.output, byte_verified=arguments.byte_verified)
    print(f"Development archive: {arguments.output}")
    for name, checksum in checksums.items():
        print(f"{checksum}  {name}")


if __name__ == "__main__":
    main()

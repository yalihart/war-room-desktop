#!/usr/bin/env python3
"""stamp_version.py X.Y.Z

Write X.Y.Z into [workspace.package] version in Cargo.toml and into every workspace
member's version in Cargo.lock. Release builds pass --locked, so both files must
agree. The stamp stays in the CI working tree: nothing is committed, so a release
cannot push to main and cannot start another release.
"""
from __future__ import annotations

import re
import sys
from pathlib import Path

XYZ = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
WORKSPACE_VERSION = re.compile(
    r'(?P<pre>\[workspace\.package\][^\[]*?\nversion\s*=\s*")(?P<ver>[^"]+)(?P<post>")',
    re.S,
)
MEMBER_PATH = re.compile(r'"([^"]+)"')


def workspace_member_names(root: Path) -> list[str]:
    cargo = (root / "Cargo.toml").read_text(encoding="utf-8")
    block = re.search(r"\[workspace\](.*?)(?:\n\[|\Z)", cargo, re.S)
    if not block:
        raise SystemExit("Cargo.toml has no [workspace] table")
    members_m = re.search(r"members\s*=\s*\[(.*?)\]", block.group(1), re.S)
    if not members_m:
        raise SystemExit("Cargo.toml has no workspace members")
    names: list[str] = []
    for rel in MEMBER_PATH.findall(members_m.group(1)):
        pkg = (root / rel / "Cargo.toml").read_text(encoding="utf-8")
        name_m = re.search(r'(?m)^name\s*=\s*"([^"]+)"', pkg)
        if not name_m:
            raise SystemExit(f"{rel}/Cargo.toml has no package name")
        names.append(name_m.group(1))
    if not names:
        raise SystemExit("workspace has no members")
    return names


def stamp_cargo_toml(path: Path, version: str) -> None:
    text = path.read_text(encoding="utf-8")
    new, n = WORKSPACE_VERSION.subn(rf"\g<pre>{version}\g<post>", text, count=1)
    if n != 1:
        raise SystemExit(f"could not stamp [workspace.package] version in {path}")
    path.write_text(new, encoding="utf-8")


def stamp_cargo_lock(path: Path, names: list[str], version: str) -> None:
    text = path.read_text(encoding="utf-8")
    wanted = set(names)
    lines = text.splitlines(keepends=True)
    i = 0
    stamped = 0
    while i < len(lines):
        if lines[i].startswith("name = "):
            name = lines[i].split("=", 1)[1].strip().strip('"')
            if name in wanted and i + 1 < len(lines) and lines[i + 1].startswith("version = "):
                nl = "\n" if lines[i + 1].endswith("\n") else ""
                lines[i + 1] = f'version = "{version}"{nl}'
                stamped += 1
                wanted.remove(name)
        i += 1
    if wanted:
        raise SystemExit(f"Cargo.lock is missing workspace packages: {sorted(wanted)}")
    if stamped != len(names):
        raise SystemExit(f"stamped {stamped} lockfile packages, expected {len(names)}")
    path.write_text("".join(lines), encoding="utf-8")


def main() -> None:
    if len(sys.argv) != 2 or not XYZ.fullmatch(sys.argv[1]):
        sys.exit("usage: stamp_version.py X.Y.Z")
    version = sys.argv[1]
    root = Path(__file__).resolve().parents[2]
    names = workspace_member_names(root)
    stamp_cargo_toml(root / "Cargo.toml", version)
    stamp_cargo_lock(root / "Cargo.lock", names, version)
    print(f"stamped {version} into Cargo.toml and {len(names)} Cargo.lock packages")


if __name__ == "__main__":
    main()

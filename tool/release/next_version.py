#!/usr/bin/env python3
"""Choose the next War Room release version.

  next_version.py
      Read [workspace.package] version from Cargo.toml, list this repository's
      releases and tags, and print the version to publish (X.Y.Z, no leading v).

  next_version.py --crate X.Y.Z --published TAG [TAG ...]
      Same choice from explicit inputs (used by the tests).

  next_version.py --assert-publishable TAG
      Exit 1 unless TAG is unused and strictly newer than every published release.

Rules:
  * No published release yet: use the crate version (today 0.1.0, so the first tag is v0.1.0).
  * Otherwise: bump the patch of the highest published X.Y.Z.
  * If Cargo.toml was raised above that highest release, use the crate version instead.
  * A tag or release that already uses a version occupies it; the choice never reuses one.

The in-app updater (crates/warroom-update) offers a release only when its version is
strictly newer than the running binary (`Version::is_newer_than`). The version chosen
here is stamped into the tree before compile, written into the signed manifests, and
used as the GitHub tag, so those three stay equal.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from pathlib import Path
from typing import Iterable, Optional

XYZ = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
TAG_XYZ = re.compile(r"^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
# Occupying tags may be a pre-release (v1.2.3-rc.1); the numeric core still counts.
OCCUPYING = re.compile(
    r"^v?(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-[0-9A-Za-z.-]+)?$"
)
CRATE_VERSION = re.compile(
    r'\[workspace\.package\][^\[]*?\nversion\s*=\s*"([^"]+)"',
    re.S,
)
MAX_COMPONENT = 10**9 - 1  # warroom-update rejects a component with more than 9 digits


def _parts(m: Optional[re.Match[str]]) -> Optional[tuple[int, int, int]]:
    if not m:
        return None
    parts = tuple(int(p) for p in m.groups())
    if any(p > MAX_COMPONENT for p in parts):
        return None
    return parts  # type: ignore[return-value]


def parse_xyz(text: str) -> Optional[tuple[int, int, int]]:
    """Crate / printed version: X.Y.Z with no leading v."""
    return _parts(XYZ.fullmatch(text.strip()))


def parse_tag(text: str) -> Optional[tuple[int, int, int]]:
    """Release tag: vX.Y.Z."""
    return _parts(TAG_XYZ.fullmatch(text.strip()))


def parse_occupying(text: str) -> Optional[tuple[int, int, int]]:
    m = OCCUPYING.fullmatch(text.strip())
    if not m:
        return None
    parts = tuple(int(p) for p in m.groups())
    if any(p > MAX_COMPONENT for p in parts):
        return None
    return parts  # type: ignore[return-value]


def format_xyz(v: tuple[int, int, int]) -> str:
    return f"{v[0]}.{v[1]}.{v[2]}"


def bump_patch(v: tuple[int, int, int]) -> tuple[int, int, int]:
    patch = v[2] + 1
    if patch > MAX_COMPONENT:
        raise ValueError(f"cannot bump patch of {format_xyz(v)}: component would exceed 9 digits")
    return (v[0], v[1], patch)


def occupying_cores(published: Iterable[str]) -> set[tuple[int, int, int]]:
    cores: set[tuple[int, int, int]] = set()
    for item in published:
        parsed = parse_occupying(item)
        if parsed is not None:
            cores.add(parsed)
    return cores


def next_version(crate: str, published: Iterable[str]) -> str:
    crate_v = parse_xyz(crate)
    if crate_v is None:
        raise ValueError(f"crate version {crate!r} is not X.Y.Z")
    occupied = occupying_cores(published)
    if not occupied:
        candidate = crate_v
    else:
        highest = max(occupied)
        candidate = crate_v if crate_v > highest else bump_patch(highest)
    while candidate in occupied:
        candidate = bump_patch(candidate)
    return format_xyz(candidate)


def read_crate_version(cargo_toml: str = "Cargo.toml") -> str:
    text = Path(cargo_toml).read_text(encoding="utf-8")
    m = CRATE_VERSION.search(text)
    if not m:
        raise ValueError(f"no [workspace.package] version in {cargo_toml}")
    return m.group(1)


def _gh_json(args: list[str]) -> object:
    env = os.environ.copy()
    proc = subprocess.run(
        ["gh", *args],
        check=False,
        capture_output=True,
        text=True,
        env=env,
    )
    if proc.returncode != 0:
        sys.stderr.write(proc.stderr)
        raise RuntimeError(f"gh {' '.join(args)} failed with exit {proc.returncode}")
    if not proc.stdout.strip():
        return []
    return json.loads(proc.stdout)


def github_published(repo: str) -> list[str]:
    """Release tags (drafts excluded) plus every git tag, so a leftover tag still occupies its version."""
    found: list[str] = []
    releases = _gh_json(["api", "--paginate", f"repos/{repo}/releases"])
    if not isinstance(releases, list):
        raise RuntimeError("unexpected releases payload")
    for rel in releases:
        if not isinstance(rel, dict) or rel.get("draft"):
            continue
        tag = rel.get("tag_name")
        if isinstance(tag, str):
            found.append(tag)
    tags = _gh_json(["api", "--paginate", f"repos/{repo}/tags"])
    if not isinstance(tags, list):
        raise RuntimeError("unexpected tags payload")
    for tag in tags:
        if isinstance(tag, dict) and isinstance(tag.get("name"), str):
            found.append(tag["name"])
    return found


def github_release_versions(repo: str) -> list[tuple[int, int, int]]:
    versions: list[tuple[int, int, int]] = []
    releases = _gh_json(["api", "--paginate", f"repos/{repo}/releases"])
    if not isinstance(releases, list):
        raise RuntimeError("unexpected releases payload")
    for rel in releases:
        if not isinstance(rel, dict) or rel.get("draft"):
            continue
        tag = rel.get("tag_name")
        if isinstance(tag, str):
            parsed = parse_occupying(tag)
            if parsed is not None:
                versions.append(parsed)
    return versions


def assert_publishable(tag: str, repo: str) -> None:
    want = parse_tag(tag)
    if want is None:
        raise ValueError(f"tag {tag!r} is not vX.Y.Z")
    occupied = occupying_cores(github_published(repo))
    if want in occupied:
        raise ValueError(f"{format_xyz(want)} is already tagged or released; refusing to reuse it")
    published = github_release_versions(repo)
    if published and want <= max(published):
        raise ValueError(
            f"{format_xyz(want)} is not newer than the latest published release "
            f"{format_xyz(max(published))}; refusing to publish an older or duplicate version"
        )


def main(argv: Optional[list[str]] = None) -> int:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--crate", help="crate version X.Y.Z (default: read Cargo.toml)")
    p.add_argument(
        "--published",
        nargs="*",
        default=None,
        help="already published tags or versions (default: query GitHub)",
    )
    p.add_argument(
        "--assert-publishable",
        metavar="TAG",
        help="exit 1 unless TAG is free and strictly newer than every GitHub release",
    )
    p.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", ""), help="owner/repo")
    args = p.parse_args(argv)

    try:
        if args.assert_publishable:
            repo = args.repo
            if not repo:
                raise ValueError("GITHUB_REPOSITORY or --repo is required")
            assert_publishable(args.assert_publishable, repo)
            print(f"{args.assert_publishable} is publishable")
            return 0

        crate = args.crate if args.crate is not None else read_crate_version()
        if args.published is not None:
            published = args.published
        else:
            repo = args.repo
            if not repo:
                raise ValueError("GITHUB_REPOSITORY or --repo is required to list releases")
            published = github_published(repo)
        print(next_version(crate, published))
        return 0
    except (ValueError, RuntimeError) as e:
        print(f"next_version: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())

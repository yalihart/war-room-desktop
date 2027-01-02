#!/usr/bin/env python3
"""check_assets.py <dist-dir> <legacy-transition true|false>: fail unless <dist-dir> holds exactly the release assets.

Steady state (false), 6 assets:
  warroom-windows-x64.exe, warroom-macos-universal.dmg, warroom-linux-x64.AppImage, manifest.json, manifest.json.sig, SHA256SUMS.txt
TRANSITIONAL (true), 14 assets: the 6 above plus the legacy manifests and the payloads v0.1.0 clients install.
TODO: remove the transitional set after the transition release.
"""
import os
import sys

STEADY = {
    "warroom-windows-x64.exe",
    "warroom-macos-universal.dmg",
    "warroom-linux-x64.AppImage",
    "manifest.json",
    "manifest.json.sig",
    "SHA256SUMS.txt",
}
LEGACY = {  # TRANSITIONAL
    "manifest-windows-x64.json",
    "manifest-windows-x64.json.sig",
    "manifest-macos-universal.json",
    "manifest-macos-universal.json.sig",
    "manifest-linux-x64.json",
    "manifest-linux-x64.json.sig",
    "warroom-macos-universal.zip",
    "warroom-linux-x64.tar.gz",
}


def expected(transition: bool) -> set:
    return STEADY | LEGACY if transition else set(STEADY)


def main():
    if len(sys.argv) != 3 or sys.argv[2] not in ("true", "false"):
        sys.exit(__doc__)
    d, transition = sys.argv[1], sys.argv[2] == "true"
    have = set(os.listdir(d))
    want = expected(transition)
    if have != want:
        print(f"::error::release assets differ from the expected set (transition={transition})")
        for n in sorted(want - have):
            print(f"  missing: {n}")
        for n in sorted(have - want):
            print(f"  unexpected: {n}")
        sys.exit(1)
    print(f"release assets: {len(have)} as expected (transition={transition})")
    for n in sorted(have):
        print(f"  {n}")


if __name__ == "__main__":
    main()

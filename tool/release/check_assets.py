#!/usr/bin/env python3
"""check_assets.py <dist-dir> [legacy-transition true|false]: fail unless <dist-dir> holds exactly the 15 release assets.

Every 0.1.1+ release publishes 15 assets:
New set (7):
  warroom-windows-x64-setup.exe, warroom-windows-x64.exe, warroom-macos-universal.dmg,
  warroom-linux-x64.AppImage, manifest.json, manifest.json.sig, SHA256SUMS.txt
Legacy set (8, required for 0.1.0 and 0.1.1-emergency.1 to .4 clients):
  manifest-windows-x64.json, manifest-windows-x64.json.sig,
  manifest-macos-universal.json, manifest-macos-universal.json.sig,
  manifest-linux-x64.json, manifest-linux-x64.json.sig,
  warroom-macos-universal.zip, warroom-linux-x64.tar.gz
Passing 'false' fails: dropping the legacy names would strand existing clients.
"""
import os
import sys

STEADY = {
    "warroom-windows-x64-setup.exe",
    "warroom-windows-x64.exe",
    "warroom-macos-universal.dmg",
    "warroom-linux-x64.AppImage",
    "manifest.json",
    "manifest.json.sig",
    "SHA256SUMS.txt",
}

LEGACY = {
    "manifest-windows-x64.json",
    "manifest-windows-x64.json.sig",
    "manifest-macos-universal.json",
    "manifest-macos-universal.json.sig",
    "manifest-linux-x64.json",
    "manifest-linux-x64.json.sig",
    "warroom-macos-universal.zip",
    "warroom-linux-x64.tar.gz",
}


def expected() -> set:
    return STEADY | LEGACY


def main():
    if len(sys.argv) not in (2, 3) or (len(sys.argv) == 3 and sys.argv[2] not in ("true", "false")):
        sys.exit(__doc__)
    d = sys.argv[1]
    if len(sys.argv) == 3 and sys.argv[2] == "false":
        print("::error::legacy assets must stay published: clients on 0.1.0 and 0.1.1-emergency.1 to .4 need them")
        sys.exit(1)
    have = set(os.listdir(d))
    want = expected()
    if have != want:
        print("::error::release assets differ from the expected set (new assets plus legacy names)")
        missing_legacy = sorted(LEGACY - have)
        if missing_legacy:
            print(f"::error::legacy asset names missing: {', '.join(missing_legacy)}")
        for n in sorted(want - have):
            print(f"  missing: {n}")
        for n in sorted(have - want):
            print(f"  unexpected: {n}")
        sys.exit(1)
    print(f"release assets: {len(have)} as expected (new assets plus legacy names)")
    for n in sorted(have):
        print(f"  {n}")


if __name__ == "__main__":
    main()

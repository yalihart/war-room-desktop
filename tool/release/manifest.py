#!/usr/bin/env python3
"""manifest.py <tag> <owner/repo> <dir> [--legacy-transition]

Write the merged `manifest.json` that crates/warroom-update/src/manifest.rs (`select`) parses:

  {"version":"X.Y.Z","platforms":{
      "linux-x64":{"os":"linux","arch":"x64","asset":"warroom-linux-x64.AppImage","url":"https://...","size":N,"sha256":"..."},
      "macos-universal":{...,"asset":"warroom-macos-universal.dmg",...},
      "windows-x64":{...,"asset":"warroom-windows-x64.exe",...}}}

Compact JSON, keys sorted; exactly these bytes are signed as manifest.json.sig.
The tag must be vX.Y.Z (the client requires the tag to equal the manifest version). All three platforms must be present.

TRANSITIONAL (--legacy-transition): also write the per-platform manifest-<os>-<arch>.json files that v0.1.0 clients read,
pointing at payloads those clients can install (bare .exe, .zip, .tar.gz). TODO: remove after the transition release.
"""
import hashlib
import json
import os
import re
import sys

PLATFORMS = [  # (os, arch, release package)
    ("linux", "x64", "warroom-linux-x64.AppImage"),
    ("macos", "universal", "warroom-macos-universal.dmg"),
    ("windows", "x64", "warroom-windows-x64.exe"),
]

LEGACY_PAYLOADS = {  # what a v0.1.0 client of that platform can unpack
    ("linux", "x64"): "warroom-linux-x64.tar.gz",
    ("macos", "universal"): "warroom-macos-universal.zip",
    ("windows", "x64"): "warroom-windows-x64.exe",
}


def entry(repo, tag, d, os_, arch, asset):
    p = os.path.join(d, asset)
    if not os.path.isfile(p):
        sys.exit(f"missing package {p}")
    with open(p, "rb") as f:
        data = f.read()
    return {
        "os": os_,
        "arch": arch,
        "asset": asset,
        "url": f"https://github.com/{repo}/releases/download/{tag}/{asset}",
        "size": len(data),
        "sha256": hashlib.sha256(data).hexdigest(),
    }


def compact(body):
    return json.dumps(body, separators=(",", ":"), sort_keys=True).encode()


def main():
    argv = [a for a in sys.argv[1:] if a != "--legacy-transition"]
    legacy = "--legacy-transition" in sys.argv[1:]
    if len(argv) != 3:
        sys.exit(__doc__)
    tag, repo, d = argv
    m = re.fullmatch(r"v(\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?)", tag)
    if not m:
        sys.exit(f"tag {tag!r} is not vX.Y.Z[-pre]")
    version = m.group(1)

    platforms = {}
    for os_, arch, asset in PLATFORMS:
        platforms[f"{os_}-{arch}"] = entry(repo, tag, d, os_, arch, asset)
    out = os.path.join(d, "manifest.json")
    with open(out, "wb") as f:
        f.write(compact({"version": version, "platforms": platforms}))
    print(f"{out} " + " ".join(f"{k}={v['size']}" for k, v in platforms.items()))

    if legacy:
        for os_, arch, _asset in PLATFORMS:
            e = entry(repo, tag, d, os_, arch, LEGACY_PAYLOADS[(os_, arch)])
            body = {"version": version, "os": os_, "arch": arch, "url": e["url"], "size": e["size"], "sha256": e["sha256"]}
            lout = os.path.join(d, f"manifest-{os_}-{arch}.json")
            with open(lout, "wb") as f:
                # v0.1.0 manifests were written without sorted keys; key order does not matter, the bytes are signed as written.
                f.write(json.dumps(body, separators=(",", ":")).encode())
            print(f"{lout} {body['size']} {body['sha256']} (legacy, transitional)")


if __name__ == "__main__":
    main()

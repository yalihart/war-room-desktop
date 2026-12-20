#!/usr/bin/env python3
"""manifest.py <tag> <owner/repo> <dir>: write manifest-<os>-<arch>.json for every platform package found in <dir>.

The format is what crates/warroom-update/src/manifest.rs parses:
  {"version","os","arch","url","size","sha256"}  (compact, exactly these bytes are signed)
The tag must be vX.Y.Z (the client requires the tag to equal the manifest version). All three platforms must be present."""
import hashlib
import json
import os
import re
import sys

PLATFORMS = [  # (os, arch, updater package)
    ("windows", "x64", "warroom-windows-x64.exe"),
    ("macos", "universal", "warroom-macos-universal.zip"),
    ("linux", "x64", "warroom-linux-x64.tar.gz"),
]


def main():
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    tag, repo, d = sys.argv[1:]
    m = re.fullmatch(r"v(\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?)", tag)
    if not m:
        sys.exit(f"tag {tag!r} is not vX.Y.Z[-pre]")
    version = m.group(1)
    for os_, arch, asset in PLATFORMS:
        p = os.path.join(d, asset)
        if not os.path.isfile(p):
            sys.exit(f"missing package {p}")
        data = open(p, "rb").read()
        body = {
            "version": version,
            "os": os_,
            "arch": arch,
            "url": f"https://github.com/{repo}/releases/download/{tag}/{asset}",
            "size": len(data),
            "sha256": hashlib.sha256(data).hexdigest(),
        }
        out = os.path.join(d, f"manifest-{os_}-{arch}.json")
        with open(out, "wb") as f:
            f.write(json.dumps(body, separators=(",", ":")).encode())
        print(f"{out} {body['size']} {body['sha256']}")


if __name__ == "__main__":
    main()

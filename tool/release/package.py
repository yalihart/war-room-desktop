#!/usr/bin/env python3
"""Package one platform's build exactly as the in-app updater unpacks it (crates/warroom-update/src/install.rs).

  package.py windows-x64     <warroom.exe>      <sounds-dir> <out-dir>
  package.py linux-x64       <warroom>          <sounds-dir> <out-dir>
  package.py macos-universal <"War Room.app">   <sounds-dir> <out-dir>   (sounds are already inside the bundle)

Updater packages (what the signed manifests point at):
  warroom-windows-x64.exe       a bare executable (the updater copies it as is; it has no `unzip` on Windows)
  warroom-linux-x64.tar.gz      `warroom` + `sounds/` (the updater extracts it with tar and swaps in `warroom`)
  warroom-macos-universal.zip   `War Room.app`, made with `ditto -c -k --keepParent` (the updater swaps the whole bundle)
First-install extra, not referenced by any manifest:
  warroom-windows-x64-portable.zip   warroom.exe + sounds/ (the app looks for sounds next to the executable)
"""
import os
import shutil
import stat
import subprocess
import sys
import tarfile
import zipfile


def add_tree(add, src, arc):
    for root, _dirs, files in os.walk(src):
        for f in sorted(files):
            p = os.path.join(root, f)
            add(p, os.path.join(arc, os.path.relpath(p, src)).replace(os.sep, "/"))


def main():
    if len(sys.argv) != 5:
        sys.exit(__doc__)
    plat, binary, sounds, out = sys.argv[1:]
    os.makedirs(out, exist_ok=True)
    if plat == "windows-x64":
        shutil.copyfile(binary, os.path.join(out, "warroom-windows-x64.exe"))
        with zipfile.ZipFile(os.path.join(out, "warroom-windows-x64-portable.zip"), "w", zipfile.ZIP_DEFLATED) as z:
            z.write(binary, "warroom.exe")
            add_tree(z.write, sounds, "sounds")
    elif plat == "linux-x64":
        def ti(info):
            info.uid = info.gid = 0
            info.uname = info.gname = "root"
            return info
        with tarfile.open(os.path.join(out, "warroom-linux-x64.tar.gz"), "w:gz") as t:
            info = t.gettarinfo(binary, "warroom")
            info.mode = 0o755
            with open(binary, "rb") as fh:
                t.addfile(ti(info), fh)
            for root, _d, files in os.walk(sounds):
                for f in sorted(files):
                    p = os.path.join(root, f)
                    arc = "sounds/" + os.path.relpath(p, sounds).replace(os.sep, "/")
                    i = t.gettarinfo(p, arc)
                    i.mode = 0o644
                    with open(p, "rb") as fh:
                        t.addfile(ti(i), fh)
    elif plat == "macos-universal":
        if not binary.rstrip("/").endswith(".app"):
            sys.exit("macos-universal needs the .app bundle")
        subprocess.run(["ditto", "-c", "-k", "--keepParent", binary, os.path.join(out, "warroom-macos-universal.zip")], check=True)
    else:
        sys.exit("unknown platform " + plat)


if __name__ == "__main__":
    main()

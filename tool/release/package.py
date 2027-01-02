#!/usr/bin/env python3
"""Package one platform's build for the release and for the in-app updater (crates/warroom-update/src/install.rs).

  package.py windows-x64     <warroom.exe>      <sounds-dir> <out-dir> [--legacy-transition]
  package.py linux-x64       <warroom>          <sounds-dir> <out-dir> [--legacy-transition]
  package.py macos-universal <"War Room.app">   <sounds-dir> <out-dir> [--legacy-transition]   (sounds are already inside the bundle)

Release packages (what the signed merged manifest.json points at):
  warroom-windows-x64.exe          the bare executable (the updater copies it as is; it has no `unzip` on Windows).
                                   Not an installer: it is the same file v0.1.0 shipped under this name.
  warroom-macos-universal.dmg      `War Room.app` + an Applications symlink, made with `hdiutil create` (macOS only).
                                   The updater mounts it read-only with `hdiutil attach`, copies the .app out and swaps the bundle.
  warroom-linux-x64.AppImage       `warroom` + `sounds/` in an AppImage (type 2 runtime). The updater stages the file as the
                                   executable and swaps it in like a bare binary.

TRANSITIONAL (--legacy-transition): also writes the payloads that v0.1.0 clients can install, for ONE transition release:
  warroom-macos-universal.zip      `War Room.app`, made with `ditto -c -k --keepParent`
  warroom-linux-x64.tar.gz         `warroom` + `sounds/`
  (Windows v0.1.0 clients install warroom-windows-x64.exe itself, so Windows needs no extra legacy payload.)
  TODO: remove the legacy payloads and this flag after the transition release.
"""
import hashlib
import os
import shutil
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
import zipfile
import zlib

# Pinned AppImage tooling (Linux packaging). Checked by sha256 before use.
APPIMAGETOOL_URL = "https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-x86_64.AppImage"
APPIMAGETOOL_SHA256 = "ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0"
RUNTIME_URL = "https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64"
RUNTIME_SHA256 = "2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d"


def add_tree(add, src, arc):
    for root, _dirs, files in os.walk(src):
        for f in sorted(files):
            p = os.path.join(root, f)
            add(p, os.path.join(arc, os.path.relpath(p, src)).replace(os.sep, "/"))


def write_tar(binary, sounds, dest):
    def ti(info):
        info.uid = info.gid = 0
        info.uname = info.gname = "root"
        return info

    with tarfile.open(dest, "w:gz") as t:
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


def fetch_pinned(url, sha256, cache_dir):
    os.makedirs(cache_dir, exist_ok=True)
    dest = os.path.join(cache_dir, os.path.basename(url) + "-" + sha256[:12])
    if not os.path.isfile(dest) or hashlib.sha256(open(dest, "rb").read()).hexdigest() != sha256:
        with urllib.request.urlopen(url, timeout=120) as r:
            data = r.read()
        if hashlib.sha256(data).hexdigest() != sha256:
            sys.exit(f"sha256 mismatch for {url}")
        with open(dest, "wb") as f:
            f.write(data)
    os.chmod(dest, 0o755)
    return dest


def png_icon(path, size=256):
    """A plain generated icon (dark rounded square with a red disc), so the AppImage has the icon appimagetool requires."""
    rows = []
    c = size / 2
    for y in range(size):
        row = bytearray([0])
        for x in range(size):
            dx, dy = x + 0.5 - c, y + 0.5 - c
            r = 28  # corner radius
            ax, ay = abs(dx) - (c - r), abs(dy) - (c - r)
            outside = ax > 0 and ay > 0 and ax * ax + ay * ay > r * r
            if outside:
                row += bytes((0, 0, 0, 0))
            elif dx * dx + dy * dy < (size * 0.28) ** 2:
                row += bytes((214, 40, 40, 255))
            else:
                row += bytes((28, 32, 40, 255))
        rows.append(bytes(row))

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)

    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    with open(path, "wb") as f:
        f.write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(b"".join(rows), 9)) + chunk(b"IEND", b""))


def build_appimage(binary, sounds, dest):
    if not shutil.which("desktop-file-validate"):
        sys.exit("desktop-file-validate not found; install desktop-file-utils")
    cache = os.environ.get("WARROOM_TOOL_CACHE") or os.path.join(tempfile.gettempdir(), "warroom-appimage-tools")
    tool = fetch_pinned(APPIMAGETOOL_URL, APPIMAGETOOL_SHA256, cache)
    runtime = fetch_pinned(RUNTIME_URL, RUNTIME_SHA256, cache)
    work = tempfile.mkdtemp(prefix="warroom-appdir-")
    try:
        extracted = os.path.join(work, "tool")
        os.makedirs(extracted)
        subprocess.run([os.path.abspath(tool), "--appimage-extract"], cwd=extracted, check=True, stdout=subprocess.DEVNULL)
        appimagetool = os.path.join(extracted, "squashfs-root", "usr", "bin", "appimagetool")
        appdir = os.path.join(work, "WarRoom.AppDir")
        os.makedirs(os.path.join(appdir, "usr", "bin"))
        shutil.copyfile(binary, os.path.join(appdir, "usr", "bin", "warroom"))
        os.chmod(os.path.join(appdir, "usr", "bin", "warroom"), 0o755)
        shutil.copytree(sounds, os.path.join(appdir, "usr", "bin", "sounds"))
        # AppRun starts the binary from its own directory, so the app finds usr/bin/sounds next to its executable.
        with open(os.path.join(appdir, "AppRun"), "w") as f:
            f.write('#!/bin/sh\nHERE="$(dirname "$(readlink -f "$0")")"\nexec "$HERE/usr/bin/warroom" "$@"\n')
        os.chmod(os.path.join(appdir, "AppRun"), 0o755)
        with open(os.path.join(appdir, "warroom.desktop"), "w") as f:
            f.write("[Desktop Entry]\nType=Application\nName=War Room\nExec=warroom\nIcon=warroom\nCategories=Utility;\nTerminal=false\n")
        png_icon(os.path.join(appdir, "warroom.png"))
        env = dict(os.environ, ARCH="x86_64")
        subprocess.run(
            [appimagetool, "--runtime-file", os.path.abspath(runtime), "--no-appstream", appdir, os.path.abspath(dest)],
            check=True,
            env=env,
            cwd=work,
        )
        os.chmod(dest, 0o755)
    finally:
        shutil.rmtree(work, ignore_errors=True)


def ico_icon(path):
    """Wrap the 256x256 PNG icon inside a standard single-image Windows .ico container."""
    tmp_png = path + ".png"
    png_icon(tmp_png, size=256)
    with open(tmp_png, "rb") as f:
        png_bytes = f.read()
    os.remove(tmp_png)
    # ICONDIR (6 bytes) + ICONDIRENTRY (16 bytes) + raw PNG bytes (width/height 0 = 256).
    header = struct.pack("<HHH", 0, 1, 1)
    entry = struct.pack("<BBBBHHII", 0, 0, 0, 0, 1, 32, len(png_bytes), 6 + 16)
    with open(path, "wb") as f:
        f.write(header + entry + png_bytes)


def write_zip(binary, sounds, dest):
    with zipfile.ZipFile(dest, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as z:
        z.write(binary, "warroom.exe")
        add_tree(z.write, sounds, "sounds")


def find_iscc():
    found = shutil.which("iscc") or shutil.which("ISCC")
    if found:
        return found
    for candidate in (
        r"C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
        r"C:\Program Files\Inno Setup 6\ISCC.exe",
    ):
        if os.path.isfile(candidate):
            return candidate
    sys.exit("Inno Setup compiler (iscc) not found")


def build_windows_installer(binary, sounds, out_dir, version):
    iss = os.path.join(os.path.dirname(os.path.abspath(__file__)), "warroom-setup.iss")
    work = tempfile.mkdtemp(prefix="warroom-win-setup-")
    try:
        icon_path = os.path.join(work, "warroom.ico")
        ico_icon(icon_path)
        cmd = [
            find_iscc(),
            f"/DMyAppVersion={version}",
            f"/DMyExePath={os.path.abspath(binary)}",
            f"/DMySoundsDir={os.path.abspath(sounds)}",
            f"/DMyOutDir={os.path.abspath(out_dir)}",
            f"/DMyIconFile={os.path.abspath(icon_path)}",
            iss,
        ]
        subprocess.run(cmd, check=True)
    finally:
        shutil.rmtree(work, ignore_errors=True)


def build_dmg(app, dest):
    if not app.rstrip("/").endswith(".app"):
        sys.exit("macos-universal needs the .app bundle")
    stage = tempfile.mkdtemp(prefix="warroom-dmg-")
    try:
        subprocess.run(["ditto", app, os.path.join(stage, "War Room.app")], check=True)
        os.symlink("/Applications", os.path.join(stage, "Applications"))
        if os.path.exists(dest):
            os.remove(dest)
        subprocess.run(
            ["hdiutil", "create", "-volname", "War Room", "-srcfolder", stage, "-ov", "-format", "UDZO", dest],
            check=True,
        )
    finally:
        shutil.rmtree(stage, ignore_errors=True)


def main():
    raw = sys.argv[1:]
    legacy = "--legacy-transition" in raw
    win_installer = "--windows-installer" in raw
    win_portable = "--windows-portable" in raw
    version = "0.1.1"
    args = []
    i = 0
    while i < len(raw):
        if raw[i] in ("--legacy-transition", "--windows-installer", "--windows-portable"):
            i += 1
        elif raw[i] == "--version" and i + 1 < len(raw):
            version = raw[i + 1]
            i += 2
        else:
            args.append(raw[i])
            i += 1
    if len(args) != 4:
        sys.exit(__doc__)
    plat, binary, sounds, out = args
    os.makedirs(out, exist_ok=True)
    if plat == "windows-x64":
        shutil.copyfile(binary, os.path.join(out, "warroom-windows-x64.exe"))
        if win_installer:
            build_windows_installer(binary, sounds, out, version)
        if win_portable:
            write_zip(binary, sounds, os.path.join(out, "warroom-windows-x64-portable.zip"))
    elif plat == "linux-x64":
        build_appimage(binary, sounds, os.path.join(out, "warroom-linux-x64.AppImage"))
        if legacy:
            write_tar(binary, sounds, os.path.join(out, "warroom-linux-x64.tar.gz"))
    elif plat == "macos-universal":
        app = binary.rstrip("/")
        build_dmg(app, os.path.join(out, "warroom-macos-universal.dmg"))
        if legacy:
            subprocess.run(["ditto", "-c", "-k", "--keepParent", app, os.path.join(out, "warroom-macos-universal.zip")], check=True)
    else:
        sys.exit("unknown platform " + plat)


if __name__ == "__main__":
    main()

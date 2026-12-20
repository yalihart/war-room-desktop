#!/bin/bash
# make_app.sh <universal-warroom-binary> <version> <sounds-dir> <out-dir>  ->  <out-dir>/War Room.app
# The app finds its sounds in the folder of its executable (crates/warroom/src/main.rs `sound_candidates`), so they go in
# Contents/MacOS/sounds. The updater unpacks the zip, takes the first FILE in Contents/MacOS as the executable, ad hoc
# re-signs the bundle and swaps the whole .app.
set -euo pipefail
bin=$1 ver=$2 sounds=$3 out=$4
app="$out/War Room.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS"
cp "$bin" "$app/Contents/MacOS/warroom"
chmod 755 "$app/Contents/MacOS/warroom"
cp -R "$sounds" "$app/Contents/MacOS/sounds"
sed "s/@VERSION@/$ver/g" "$(dirname "$0")/Info.plist.in" > "$app/Contents/Info.plist"
echo "$app"

#!/usr/bin/env bash
set -euo pipefail

# Regenerates scripts/macos/PDH.icns (macOS: sips, iconutil). Run by hand; the release copies the committed file.
root=$(cd "$(dirname "$0")/../.." && pwd)
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT

python3 -I "$root/scripts/macos/make-icon.py" "$t/icon.png"
mkdir "$t/PDH.iconset"
for s in 16 32 128 256 512; do
  sips -z $s $s "$t/icon.png" --out "$t/PDH.iconset/icon_${s}x${s}.png" >/dev/null
  d=$((s*2))
  sips -z $d $d "$t/icon.png" --out "$t/PDH.iconset/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$t/PDH.iconset" -o "$root/scripts/macos/PDH.icns"
echo "wrote scripts/macos/PDH.icns"

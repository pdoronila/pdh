#!/usr/bin/env bash
# Builds a PDH.app bundle from a staged release directory (scripts/release.sh). Usage: make-app.sh <staged release dir> <out>/PDH.app <version>. Env overrides: PDH_BUNDLE_ID (default dev.pdh.PDH), PDH_MACOS_MIN (default 13.0).
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)

die() { printf 'error: %s\n' "$*" >&2; exit 1; }

[ $# -eq 3 ] || die "usage: make-app.sh <staged release dir> <out>/PDH.app <version>"
staged=${1%/}; app=${2%/}; version=$3
bundle_id=${PDH_BUNDLE_ID:-dev.pdh.PDH}
min_macos=${PDH_MACOS_MIN:-13.0}
icon="$root/scripts/macos/PDH.icns"
case "$app" in *.app) ;; *) die "$app must end in .app" ;; esac
for b in pdh pdh-gui pdh-tui; do [ -f "$staged/bin/$b" ] || die "$staged/bin/$b not found"; done
[ -d "$staged/profiles" ] || die "$staged/profiles not found"
[ -f "$icon" ] || die "$icon not found; run scripts/macos/make-icon.sh"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
for b in pdh-gui pdh pdh-tui; do cp -f "$staged/bin/$b" "$app/Contents/MacOS/"; chmod +x "$app/Contents/MacOS/$b"; done
for d in profiles plugins-dist agents pipelines catalog skills; do
  [ -d "$staged/$d" ] && cp -R "$staged/$d" "$app/Contents/Resources/"
done
cp "$icon" "$app/Contents/Resources/PDH.icns"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>PDH</string>
	<key>CFBundleExecutable</key>
	<string>pdh-gui</string>
	<key>CFBundleIconFile</key>
	<string>PDH</string>
	<key>CFBundleIdentifier</key>
	<string>$bundle_id</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>PDH</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>$version</string>
	<key>CFBundleVersion</key>
	<string>$version</string>
	<key>LSApplicationCategoryType</key>
	<string>public.app-category.developer-tools</string>
	<key>LSMinimumSystemVersion</key>
	<string>$min_macos</string>
	<key>NSHighResolutionCapable</key>
	<true/>
	<key>NSPrincipalClass</key>
	<string>NSApplication</string>
</dict>
</plist>
PLIST
printf 'APPL????' >"$app/Contents/PkgInfo"
plutil -lint "$app/Contents/Info.plist" >/dev/null || die "bad Info.plist"
echo "built $app"

#!/usr/bin/env bash
# Signs PDH's macOS release binaries (docs/releasing.md, "Signing and notarization").
#
#   APPLE_SIGNING_IDENTITY="Developer ID Application: Jane Doe (TEAMID1234)" just sign
#   APPLE_SIGNING_IDENTITY=- just sign dist/pdh-0.2.0-macos-arm64   # ad-hoc: exercises the script
#
# Arguments: staged release directories, binaries, .app bundles or .dmg files;
# none means every dist/pdh-*-macos-*/ directory. In a directory every Mach-O
# file is signed (bin/* and the process plugins inside plugins-dist/), one by
# one, never --deep:
#
#   codesign --force --options runtime --timestamp --sign "$APPLE_SIGNING_IDENTITY"
#
# plus scripts/macos/pdh.entitlements for `pdh` (wasmtime needs executable
# memory). Universal binaries are signed as they are, so sign after lipo:
# `just release` does. A .dmg is signed without the runtime options. A .app is
# signed inside out: every Mach-O in it except the main executable, one by
# one (pdh keeps its entitlements), then the bundle itself signs the main
# executable (CFBundleExecutable) with the bundle's Info.plist, with
# --options runtime.
#
# Without APPLE_SIGNING_IDENTITY it signs nothing and exits 0, so unsigned
# local builds are unchanged. The identity `-` signs ad-hoc (no timestamp):
# good for testing, not for distribution or notarization.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
entitlements="$root/scripts/macos/pdh.entitlements"
identity=${APPLE_SIGNING_IDENTITY:-}

say() { printf '%s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

if [ -z "$identity" ]; then
  say "signing skipped: APPLE_SIGNING_IDENTITY is not set (the build stays unsigned)"
  exit 0
fi
[ "$(uname -s)" = Darwin ] || die "signing needs macOS (codesign)"
command -v codesign >/dev/null 2>&1 || die "no codesign (install the Xcode command line tools)"
[ -f "$entitlements" ] || die "missing $entitlements"

timestamp=--timestamp
[ "$identity" != - ] || timestamp=--timestamp=none

is_macho() { file -b "$1" 2>/dev/null | grep -q '^Mach-O'; }

signed=0
sign_binary() {
  local f=$1
  local args=(--force --options runtime "$timestamp" --sign "$identity")
  if [ "$(basename "$f")" = pdh ]; then args+=(--entitlements "$entitlements"); fi
  codesign "${args[@]}" "$f" || die "codesign failed on $f"
  codesign --verify --strict "$f" || die "the signature on $f does not verify"
  say "signed  ${f#"$root"/}"
  signed=$((signed + 1))
}

sign_dmg() {
  local f=$1
  codesign --force "$timestamp" --sign "$identity" "$f" || die "codesign failed on $f"
  codesign --verify --strict "$f" || die "the signature on $f does not verify"
  say "signed  ${f#"$root"/}"
  signed=$((signed + 1))
}

sign_app() {
  local app=${1%/} main f
  [ -f "$app/Contents/Info.plist" ] || die "$app has no Contents/Info.plist"
  main=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$app/Contents/Info.plist") \
    || die "$app/Contents/Info.plist has no CFBundleExecutable"
  [ -f "$app/Contents/MacOS/$main" ] || die "$app has no Contents/MacOS/$main"
  while IFS= read -r f; do
    [ "$f" != "$app/Contents/MacOS/$main" ] || continue
    if is_macho "$f"; then sign_binary "$f"; fi
  done < <(find "$app" -type f ! -path "$app/Contents/_CodeSignature/*" | sort)
  codesign --force --options runtime "$timestamp" --sign "$identity" "$app" || die "codesign failed on $app"
  # Apple's strict deep check does not like the Mach-O files (process plugins)
  # the release ships under Contents/Resources/plugins-dist: those are signed
  # individually above, so fall back to the non-deep check for those failures.
  if ! out=$(codesign --verify --deep --strict "$app" 2>&1); then
    if printf '%s\n' "$out" | grep -q 'Contents/Resources/plugins-dist'; then
      codesign --verify --strict "$app" || die "the signature on $app does not verify"
    else
      printf '%s\n' "$out" >&2
      die "the signature on $app does not verify"
    fi
  fi
  say "signed  ${app#"$root"/}"
  signed=$((signed + 1))
}

sign_path() {
  local p=$1 f
  if [ -d "$p" ] && [[ ${p%/} == *.app ]]; then sign_app "$p"
  elif [ -d "$p" ]; then
    # Regular files only: symlinks point at something signed on its own.
    while IFS= read -r f; do
      if is_macho "$f"; then sign_binary "$f"; fi
    done < <(find "$p" -type f | sort)
  elif [ -f "$p" ]; then
    case "$p" in
      *.dmg) sign_dmg "$p" ;;
      *) is_macho "$p" || die "$p is not a Mach-O binary, a .dmg, a .app or a directory"; sign_binary "$p" ;;
    esac
  else
    die "no such file or directory: $p"
  fi
}

paths=("$@")
if [ ${#paths[@]} -eq 0 ]; then
  for d in "$root"/dist/pdh-*-macos-*/; do
    if [ -d "$d" ]; then paths+=("${d%/}"); fi
  done
  [ ${#paths[@]} -gt 0 ] || die "nothing to sign: no dist/pdh-*-macos-*/ (run \`just release\` first, or name paths)"
fi

if [ "$identity" = - ]; then say "signing ad-hoc (identity -): not for distribution"; fi
for p in "${paths[@]}"; do sign_path "$p"; done
[ "$signed" -gt 0 ] || die "found no Mach-O binaries to sign in: ${paths[*]}"
say "signed $signed file(s)"

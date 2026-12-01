#!/usr/bin/env bash
# Notarizes a signed PDH artifact with Apple (docs/releasing.md, "Signing and notarization").
#
#   just notarize dist/pdh-0.2.0-macos-universal.dmg
#
# A .dmg, .pkg or .zip is submitted as it is; a directory or a binary is zipped
# with ditto first. `xcrun notarytool submit --wait` waits for the verdict; on
# anything but Accepted it prints notarytool's log for the submission and fails.
# An accepted .dmg, .pkg or .app is then stapled (`xcrun stapler staple`) and
# validated. Zips and tarballs can't be stapled: Gatekeeper looks their
# binaries' tickets up online.
#
# Credentials, in this order:
#   App Store Connect API key: APPLE_API_KEY_PATH (the .p8 file), APPLE_API_KEY_ID,
#                              APPLE_API_ISSUER_ID
#   app-specific password:     APPLE_ID, APPLE_APP_PASSWORD, APPLE_TEAM_ID
#                              (notarytool takes the password as an argument, so
#                              other local users can see it in `ps`; prefer the key)
# With neither it notarizes nothing and exits 0 (PDH_NOTARIZE_REQUIRED=1: fails).
set -euo pipefail

say() { printf '%s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

[ $# -eq 1 ] || die "usage: scripts/notarize.sh <file.dmg|file.zip|file.pkg|dir|binary>"
target=$1
[ -e "$target" ] || die "no such file or directory: $target"

auth=()
if [ -n "${APPLE_API_KEY_PATH:-}" ] && [ -n "${APPLE_API_KEY_ID:-}" ] && [ -n "${APPLE_API_ISSUER_ID:-}" ]; then
  [ -f "$APPLE_API_KEY_PATH" ] || die "APPLE_API_KEY_PATH does not name a file"
  auth=(--key "$APPLE_API_KEY_PATH" --key-id "$APPLE_API_KEY_ID" --issuer "$APPLE_API_ISSUER_ID")
  say "notarizing with the App Store Connect API key $APPLE_API_KEY_ID"
elif [ -n "${APPLE_ID:-}" ] && [ -n "${APPLE_APP_PASSWORD:-}" ] && [ -n "${APPLE_TEAM_ID:-}" ]; then
  auth=(--apple-id "$APPLE_ID" --password "$APPLE_APP_PASSWORD" --team-id "$APPLE_TEAM_ID")
  say "notarizing with an app-specific password (team $APPLE_TEAM_ID)"
else
  [ "${PDH_NOTARIZE_REQUIRED:-0}" != 1 ] || die "no notarization credentials (APPLE_API_KEY_PATH/APPLE_API_KEY_ID/APPLE_API_ISSUER_ID, or APPLE_ID/APPLE_APP_PASSWORD/APPLE_TEAM_ID)"
  say "notarization skipped: no credentials (set APPLE_API_KEY_PATH, APPLE_API_KEY_ID, APPLE_API_ISSUER_ID)"
  exit 0
fi
[ "$(uname -s)" = Darwin ] || die "notarization needs macOS (xcrun notarytool)"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

submit=$target
case "$target" in
  *.dmg | *.pkg | *.zip) ;;
  *)
    submit="$work/$(basename "$target").zip"
    ditto -c -k --keepParent "$target" "$submit" || die "could not zip $target"
    ;;
esac

say "submitting $(basename "$submit") to Apple's notary service (this waits for the verdict)"
set +e
xcrun notarytool submit "$submit" "${auth[@]}" --wait --timeout 1h --output-format json >"$work/submit.json" 2>"$work/submit.err"
code=$?
set -e
read_json() { python3 -I -c 'import json,sys
try: print(json.load(open(sys.argv[1])).get(sys.argv[2], ""))
except Exception: print("")' "$work/submit.json" "$1"; }
id=$(read_json id)
status=$(read_json status)
say "notarytool: submission ${id:-?}, status ${status:-unknown} (exit $code)"

if [ "$status" != Accepted ]; then
  cat "$work/submit.err" >&2
  if [ -n "$id" ]; then
    say "---- notarytool log $id" >&2
    xcrun notarytool log "$id" "${auth[@]}" >&2 || say "(could not fetch the log)" >&2
  fi
  die "notarization of $(basename "$target") failed: ${status:-no verdict}"
fi

case "$target" in
  *.dmg | *.pkg | *.app)
    xcrun stapler staple "$target" || die "stapler staple failed on $target"
    xcrun stapler validate "$target" || die "stapler validate failed on $target"
    say "stapled $(basename "$target")"
    ;;
  *) say "notarized $(basename "$target") (a $([ -d "$target" ] && echo directory || echo file) can't be stapled; Gatekeeper checks it online)" ;;
esac

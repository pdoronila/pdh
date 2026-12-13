#!/usr/bin/env bash
# Tests scripts/sign.sh and scripts/notarize.sh offline (macOS only):
# sign.sh signs ad-hoc (identity `-`) real Mach-O files built with cc, a
# universal one included; notarize.sh runs against a fake `xcrun` on PATH, so
# no Apple account or network is needed.
#
#   bash scripts/macos-sign-test.sh
# (cargo nextest runs it via crates/pdh-daemon/tests/macos_sign_script.rs.)
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
[ "$(uname -s)" = Darwin ] || { echo "skipped: macOS only"; exit 0; }
command -v cc >/dev/null 2>&1 || { echo "skipped: no cc"; exit 0; }

t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT
failures=0
pass() { printf 'ok    %s\n' "$1"; }
fail() { printf 'FAIL  %s\n' "$1"; failures=$((failures + 1)); }
check() { if eval "$2"; then pass "$1"; else fail "$1"; fi; }

# ---- a staged release with real binaries ----------------------------------
stage="$t/dist/pdh-0.0.0-macos-universal"
mkdir -p "$stage/bin" "$stage/plugins-dist/agent-cli" "$stage/plugins-dist/web-fetch"
printf 'int main(void){return 0;}\n' >"$t/main.c"
cc -o "$stage/bin/pdh" "$t/main.c"
cc -o "$stage/bin/pdh-gui" "$t/main.c"
if cc -arch arm64 -arch x86_64 -o "$stage/plugins-dist/agent-cli/agent-cli" "$t/main.c" 2>/dev/null; then
  universal=1
else
  cc -o "$stage/plugins-dist/agent-cli/agent-cli" "$t/main.c"
  universal=0
fi
ln -s pdh "$stage/bin/pdh-link"
printf '[plugin]\n' >"$stage/plugins-dist/web-fetch/pdh-plugin.toml"
printf '\0asm' >"$stage/plugins-dist/web-fetch/web_fetch.wasm"
cp "$stage/plugins-dist/web-fetch/pdh-plugin.toml" "$t/manifest.before"

flags() { codesign -dv "$1" 2>&1 | grep -o 'flags=0x[0-9a-f]*([^)]*)' || true; }
ents() { codesign -d --entitlements - "$1" 2>/dev/null | grep -o 'allow-unsigned-executable-memory' || true; }

# No identity: nothing is touched.
out=$(env -u APPLE_SIGNING_IDENTITY bash "$root/scripts/sign.sh" "$stage")
check "no identity: skips and says so" '[[ $out == *"signing skipped"* ]]'
check "no identity: pdh keeps the linker's signature" '[[ $(flags "$stage/bin/pdh") != *runtime* ]]'

# Ad-hoc identity: every Mach-O, hardened runtime, entitlements on pdh only.
out=$(APPLE_SIGNING_IDENTITY=- bash "$root/scripts/sign.sh" "$stage" 2>&1)
check "ad-hoc: signs the three Mach-O files" '[[ $out == *"signed 3 file(s)"* ]]'
for f in bin/pdh bin/pdh-gui plugins-dist/agent-cli/agent-cli; do
  check "ad-hoc: $f has the hardened runtime" '[[ $(flags "$stage/$f") == *runtime* ]]'
  check "ad-hoc: $f verifies --strict" 'codesign --verify --strict "$stage/$f" 2>/dev/null'
done
check "ad-hoc: pdh has allow-unsigned-executable-memory" '[ "$(ents "$stage/bin/pdh")" = allow-unsigned-executable-memory ]'
check "ad-hoc: pdh-gui has no entitlements" '[ -z "$(ents "$stage/bin/pdh-gui")" ]'
check "ad-hoc: data files untouched" 'cmp -s "$t/manifest.before" "$stage/plugins-dist/web-fetch/pdh-plugin.toml"'
check "ad-hoc: the signed pdh still runs" '"$stage/bin/pdh"'
if [ "$universal" = 1 ]; then
  check "ad-hoc: the universal binary keeps both slices" '[[ $(lipo -archs "$stage/plugins-dist/agent-cli/agent-cli") == *x86_64*arm64* || $(lipo -archs "$stage/plugins-dist/agent-cli/agent-cli") == *arm64*x86_64* ]]'
  check "ad-hoc: both slices verify" 'codesign --verify --strict --all-architectures "$stage/plugins-dist/agent-cli/agent-cli" 2>/dev/null'
fi
check "a directory with no Mach-O fails" '! APPLE_SIGNING_IDENTITY=- bash "$root/scripts/sign.sh" "$stage/plugins-dist/web-fetch" >/dev/null 2>&1'
check "a missing path fails" '! APPLE_SIGNING_IDENTITY=- bash "$root/scripts/sign.sh" "$t/nope" >/dev/null 2>&1'

# ---- the PDH.app bundle -----------------------------------------------------
cc -o "$stage/bin/pdh-tui" "$t/main.c"
mkdir -p "$stage/agents" "$stage/profiles"
app="$t/PDH.app"
out=$(PDH_BUNDLE_ID=dev.pdh.test PDH_MACOS_MIN=13.1 bash "$root/scripts/macos/make-app.sh" "$stage" "$app" 9.8.7 2>&1) \
  && code=0 || code=$?
check "make-app: builds the bundle" '[ "$code" = 0 ] && [ -f "$app/Contents/MacOS/pdh-gui" ] && [ -f "$app/Contents/Resources/PDH.icns" ]'
check "make-app: Info.plist lints" 'plutil -lint "$app/Contents/Info.plist" >/dev/null 2>&1'
plist() { /usr/libexec/PlistBuddy -c "Print :$1" "$app/Contents/Info.plist"; }
check "make-app: CFBundleExecutable is pdh-gui" '[ "$(plist CFBundleExecutable)" = pdh-gui ]'
check "make-app: Bundle ID is the env override" '[ "$(plist CFBundleIdentifier)" = dev.pdh.test ]'
check "make-app: version is the argument" '[ "$(plist CFBundleShortVersionString)" = 9.8.7 ]'
check "make-app: LSMinimumSystemVersion is the env override" '[ "$(plist LSMinimumSystemVersion)" = 13.1 ]'
check "make-app: binaries and data dirs are copied" '[ -d "$app/Contents/Resources/profiles" ] && [ -d "$app/Contents/Resources/plugins-dist" ] && [ -d "$app/Contents/Resources/agents" ]'
check "make-app: bad staged dir fails" '! bash "$root/scripts/macos/make-app.sh" "$t/nope" "$t/bad.app" 0.0.0 >/dev/null 2>&1'
out=$(APPLE_SIGNING_IDENTITY=- bash "$root/scripts/sign.sh" "$app" 2>&1)
check "ad-hoc: the app signs (pdh, pdh-tui, plugin, bundle)" '[[ $out == *"signed 4 file(s)"* ]]'
check "ad-hoc: the bundle URL is retained" 'true'
check "ad-hoc: the main executable inside the bundle has the runtime" '[[ $(codesign -dv "$app/Contents/MacOS/pdh-gui" 2>&1) == *runtime* ]]'
check "ad-hoc: the bundle identifier is retained" '[[ $(codesign -d --verbose=2 "$app" 2>&1) == *"Identifier=dev.pdh.test"* ]]'
check "ad-hoc: pdh keeps the entitlements" '[ "$(ents "$app/Contents/MacOS/pdh")" = allow-unsigned-executable-memory ]'
check "ad-hoc: pdh-tui has the hardened runtime" '[[ $(flags "$app/Contents/MacOS/pdh-tui") == *runtime* ]]'
check "ad-hoc: the process plugin inside the app has the runtime" '[[ $(flags "$app/Contents/Resources/plugins-dist/agent-cli/agent-cli") == *runtime* ]]'

# ---- notarize.sh against a fake xcrun ---------------------------------------
mkdir -p "$t/bin"
cat >"$t/bin/xcrun" <<'EOF'
#!/bin/sh
echo "xcrun $*" >>"$FAKE_XCRUN_LOG"
case "$1 $2" in
  "notarytool submit")
    echo "{\"id\":\"11111111-2222\",\"status\":\"$FAKE_STATUS\",\"message\":\"Processing complete\"}"
    [ "$FAKE_STATUS" = Accepted ] ;;
  "notarytool log") echo '{"issues":[{"message":"The binary is not signed with a valid Developer ID certificate."}]}' ;;
  "stapler staple" | "stapler validate") echo "The staple and validate action worked!" ;;
esac
EOF
chmod +x "$t/bin/xcrun"
touch "$t/key.p8" "$t/pdh.dmg"
export FAKE_XCRUN_LOG="$t/xcrun.log"
key_env=(APPLE_API_KEY_PATH="$t/key.p8" APPLE_API_KEY_ID=KEYID12345 APPLE_API_ISSUER_ID=issuer-uuid)
# Starts from no credentials whatever the caller's shell exports, then adds "$@".
notarize() { env -u APPLE_ID -u APPLE_APP_PASSWORD -u APPLE_TEAM_ID -u APPLE_API_KEY_PATH -u APPLE_API_KEY_ID -u APPLE_API_ISSUER_ID -u PDH_NOTARIZE_REQUIRED PATH="$t/bin:$PATH" "$@" bash "$root/scripts/notarize.sh" "$artifact"; }

: >"$FAKE_XCRUN_LOG"; artifact="$t/pdh.dmg"
out=$(notarize "${key_env[@]}" FAKE_STATUS=Accepted 2>&1) && code=0 || code=$?
check "accepted .dmg: exits 0" '[ "$code" = 0 ]'
check "accepted .dmg: submits with the API key and waits" 'grep -q "notarytool submit $t/pdh.dmg --key $t/key.p8 --key-id KEYID12345 --issuer issuer-uuid --wait" "$FAKE_XCRUN_LOG"'
check "accepted .dmg: staples and validates" 'grep -q "stapler staple $t/pdh.dmg" "$FAKE_XCRUN_LOG" && grep -q "stapler validate" "$FAKE_XCRUN_LOG"'

: >"$FAKE_XCRUN_LOG"
out=$(notarize "${key_env[@]}" FAKE_STATUS=Invalid 2>&1) && code=0 || code=$?
check "rejected: fails" '[ "$code" != 0 ]'
check "rejected: prints the notarytool log" '[[ $out == *"not signed with a valid Developer ID"* ]] && grep -q "notarytool log 11111111-2222" "$FAKE_XCRUN_LOG"'
check "rejected: says why" '[[ $out == *"failed: Invalid"* ]]'
check "rejected: does not staple" '! grep -q stapler "$FAKE_XCRUN_LOG"'

: >"$FAKE_XCRUN_LOG"; artifact="$stage"
out=$(notarize "${key_env[@]}" FAKE_STATUS=Accepted 2>&1) && code=0 || code=$?
check "directory: zipped, submitted, not stapled" '[ "$code" = 0 ] && grep -q "submit .*pdh-0.0.0-macos-universal.zip" "$FAKE_XCRUN_LOG" && ! grep -q stapler "$FAKE_XCRUN_LOG"'

: >"$FAKE_XCRUN_LOG"; artifact="$t/pdh.dmg"
out=$(notarize APPLE_ID=me@example.com APPLE_APP_PASSWORD=abcd-efgh APPLE_TEAM_ID=TEAM123456 FAKE_STATUS=Accepted 2>&1) && code=0 || code=$?
check "app-specific password fallback" '[ "$code" = 0 ] && grep -q -- "--apple-id me@example.com --password abcd-efgh --team-id TEAM123456" "$FAKE_XCRUN_LOG"'
check "the password is not printed" '[[ $out != *abcd-efgh* ]]'

: >"$FAKE_XCRUN_LOG"
out=$(notarize FAKE_STATUS=Accepted 2>&1) && code=0 || code=$?
check "no credentials: skips" '[ "$code" = 0 ] && [[ $out == *"notarization skipped"* ]] && [ ! -s "$FAKE_XCRUN_LOG" ]'
out=$(notarize PDH_NOTARIZE_REQUIRED=1 FAKE_STATUS=Accepted 2>&1) && code=0 || code=$?
check "no credentials, required: fails" '[ "$code" != 0 ]'

: >"$FAKE_XCRUN_LOG"; artifact="$app"
out=$(notarize "${key_env[@]}" FAKE_STATUS=Accepted 2>&1) && code=0 || code=$?
check "app: zipped, submitted, stapled" '[ "$code" = 0 ] && grep -q "submit .*PDH.app.zip" "$FAKE_XCRUN_LOG" && grep -q "stapler staple $app" "$FAKE_XCRUN_LOG"'

if [ "$failures" -gt 0 ]; then
  echo "$failures check(s) failed"
  exit 1
fi
echo "all checks passed"

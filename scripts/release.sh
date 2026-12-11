#!/usr/bin/env bash
# Builds the macOS release tarballs for PDH.
#
#   just release             # version from Cargo.toml, host arch + universal
#   just release 0.2.0       # the same build, named 0.2.0
#   PDH_RELEASE_UNIVERSAL=0 just release
#
# What it does: builds the plugins (`just plugins`, so plugins-dist is fresh),
# the `pdh` binary, the TUI, the GUI and the native process plugins with
# `--release --locked`, stages them with the data directories a release needs
# (profiles/, agents/, pipelines/, catalog/, skills/, README, LICENSE) and packs
# dist/pdh-<version>-macos-<arch>.tar.gz plus its .sha256. With lipo it then
# cross-builds the other architecture, merges every native binary into a
# universal one and packs dist/pdh-<version>-macos-universal.tar.gz the same way.
#
# Unpack it and run from the unpacked directory (profiles reference
# ../plugins-dist/... relative to themselves), or copy profiles/ into
# $PDH_HOME/profiles and the binaries onto your PATH. See docs/releasing.md.
#
# Linux and Windows are not supported yet (see release_linux / release_windows).
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

dist="$root/dist"
universal=${PDH_RELEASE_UNIVERSAL:-1}

# The native binaries a release ships, as "<package>:<bin>".
packages=(
  pdh-daemon:pdh
  pdh-tui:pdh-tui
  pdh-gui:pdh-gui
  model-claude-sdk:model-claude-sdk
  mcp-bridge:mcp-bridge
  agent-cli:agent-cli
)
# The process plugins whose binaries live inside plugins-dist/.
proc_plugins=(model-claude-sdk mcp-bridge agent-cli)

# Signing and notarization (docs/releasing.md): only with APPLE_SIGNING_IDENTITY
# set; without it the release is unsigned, as before. PDH_NOTARIZE=0 signs but
# skips notarization (and the identity `-`, ad-hoc, never notarizes).
identity=${APPLE_SIGNING_IDENTITY:-}
notarize=${PDH_NOTARIZE:-1}
[ "$identity" != - ] || notarize=0

say() { printf '%s\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

# `--release --locked`, plus `--target <triple>` while cross-building. `--bin`
# applies to every -p, so each binary is built on its own.
cargo_release() {
  # With no_web=1 only the three host binaries are rebuilt, with the no-web
  # feature; the process plugins are the same in both variants.
  local target=${1:-} package bin
  for entry in "${packages[@]}"; do
    package=${entry%%:*}
    bin=${entry##*:}
    # Every release `pdh` is built without self-hosting (ADR 0043): it has
    # no PDH source to improve.
    local feature=()
    [ "$package" != pdh-daemon ] || feature=(--features no-selfhost)
    if [ "${no_web:-0}" = 1 ]; then
      case "$package" in
        pdh-daemon) feature=(--features no-web,no-selfhost) ;;
        pdh-tui | pdh-gui) feature=(--features no-web) ;;
        *) continue ;;
      esac
    fi
    if [ -n "$target" ]; then
      cargo build --release --locked --target "$target" -p "$package" --bin "$bin" ${feature[@]+"${feature[@]}"}
    else
      cargo build --release --locked -p "$package" --bin "$bin" ${feature[@]+"${feature[@]}"}
    fi
  done
}

# The version in the root Cargo.toml ([workspace.package] version), spaces trimmed.
workspace_version() {
  sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -n 1 | tr -d '[:space:]'
}

# The architecture as it appears in file names: arm64, x86_64.
arch_name() { case "$(uname -m)" in arm64 | aarch64) echo arm64 ;; *) uname -m ;; esac; }

# The rust target triple for an architecture name.
arch_triple() { case "$1" in arm64) echo aarch64-apple-darwin ;; x86_64) echo x86_64-apple-darwin ;; esac; }

resolve_version() {
  local asked=${1:-} found
  found=$(workspace_version)
  [ -n "$found" ] || die "no [workspace.package] version in Cargo.toml"
  if [ -z "$asked" ]; then
    version=$found
    return 0
  fi
  version=$asked
  if [ "$asked" != "$found" ]; then
    warn "naming this release $asked, but Cargo.toml says $found (the binaries report $found); bump Cargo.toml to keep them in step"
  fi
}

# Stage the packaged tree: <dir>. The plugins and the host binaries must be built.
stage() {
  local out=$1 arch=$2 file bin
  rm -rf "$out"
  mkdir -p "$out/bin" "$out/plugins-dist"
  for entry in "${packages[@]}"; do
    bin=${entry##*:}
    cp "target/release/$bin" "$out/bin/"
  done
  cp -R plugins-dist/. "$out/plugins-dist/"
  # Data the daemon reads from the working directory (or $PDH_HOME): profiles
  # name their plugins as ../plugins-dist/<name>, so they travel together.
  for dir in profiles agents pipelines catalog skills; do cp -R "$dir" "$out/"; done
  # No self-hosting in a release (ADR 0043): its agent, patch and skill stay out.
  rm -rf "$out/agents/self-improve.toml" "$out/profiles/patches/selfhost.toml" \
    "$out/skills/pdh-self-hosting"
  if [ "${no_web:-0}" = 1 ]; then
    # The no-web variant has no web plugin and no web patch.
    rm -rf "$out"/plugins-dist/web-* "$out/profiles/patches/web.toml"
  fi
  cp README.md "$out/"
  for file in LICENSE*; do
    if [ -f "$file" ]; then cp "$file" "$out/"; fi
  done
  cat >"$out/INSTALL.txt" <<EOF
PDH $version ($arch), built $(date -u +%Y-%m-%d).

Unpack the tarball and stay in the unpacked directory, so that ./profiles and
./plugins-dist resolve:

  tar xzf pdh-$version-macos-$arch.tar.gz
  cd pdh-$version-macos-$arch
  ./bin/pdh daemon status          # starts the daemon on demand
  ./bin/pdh tui                    # or: ./bin/pdh gui
  ./bin/pdh run --profile coding --workspace /path/to/your/repo

Or install it: copy bin/* to a directory on your PATH (the GUI and the TUI are
found next to \`pdh\`), and copy profiles/ (and agents/, pipelines/, catalog/,
skills/) into \$PDH_HOME (default ~/.pdh), where later starts find them:

  mkdir -p ~/.pdh && cp -R profiles agents pipelines catalog skills ~/.pdh/
  cp -R plugins-dist ~/.pdh/

Provider keys live in the OS keychain: ./bin/pdh auth add <provider>.
EOF
  if [ -n "$identity" ] && [ "$notarize" != 0 ]; then
    cat >>"$out/INSTALL.txt" <<EOF

The binaries are signed with a Developer ID and notarized by Apple. The .dmg
of the same release carries a stapled ticket; a tarball can't, so Gatekeeper
checks the binaries' tickets online the first time they run.
EOF
  else
    cat >>"$out/INSTALL.txt" <<EOF

This build is not signed and notarized, so macOS may quarantine it;
"xattr -dr com.apple.quarantine ." in the unpacked directory clears that.
EOF
  fi
}

# Signs the staged <dist>/<name>/ and, with notarization on, puts it in
# <name>.dmg, signs, notarizes and staples that. Apple's notary service checks
# every binary inside the .dmg, so the tarball packed next from the same signed
# files holds notarized binaries too. Nothing without APPLE_SIGNING_IDENTITY.
sign_and_notarize() {
  local name=$1 dmg="$dist/$1.dmg" try
  [ -n "$identity" ] || return 0
  say "-- signing dist/$name"
  APPLE_SIGNING_IDENTITY="$identity" bash "$root/scripts/sign.sh" "$dist/$name"
  if [ "$notarize" = 0 ]; then
    say "notarization skipped (PDH_NOTARIZE=0 or an ad-hoc identity)"
    return 0
  fi
  say "-- dist/$name.dmg"
  rm -f "$dmg" "$dmg.sha256"
  # hdiutil puts a single -srcfolder's contents at the volume root; wrap it so
  # the volume holds the one folder to drag out (cp -c clones on APFS).
  local wrap="$dist/.dmg-$name"
  rm -rf "$wrap" && mkdir -p "$wrap"
  cp -Rc "$dist/$name" "$wrap/" 2>/dev/null || cp -R "$dist/$name" "$wrap/"
  # hdiutil sometimes fails with "Resource busy" right after a build; retry.
  for try in 1 2 3; do
    if hdiutil create -quiet -volname "PDH $version" -srcfolder "$wrap" -format UDZO -ov "$dmg"; then break; fi
    [ "$try" -lt 3 ] || { rm -rf "$wrap"; die "hdiutil create failed for $dmg"; }
    sleep 5
  done
  rm -rf "$wrap"
  APPLE_SIGNING_IDENTITY="$identity" bash "$root/scripts/sign.sh" "$dmg"
  PDH_NOTARIZE_REQUIRED=1 bash "$root/scripts/notarize.sh" "$dmg"
  (cd "$dist" && shasum -a 256 "$name.dmg" >"$name.dmg.sha256")
  say "packed  dist/$name.dmg  ($(ls -lh "$dmg" | awk '{print $5}'))"
}

# tar + sha256, both with paths relative to dist/ so `shasum -c` works there.
pack() {
  local name=$1
  rm -f "$dist/$name.tar.gz" "$dist/$name.tar.gz.sha256"
  # COPYFILE_DISABLE keeps macOS tar from adding ._ AppleDouble entries.
  COPYFILE_DISABLE=1 tar --no-xattrs -czf "$dist/$name.tar.gz" -C "$dist" "$name"
  (cd "$dist" && shasum -a 256 "$name.tar.gz" >"$name.tar.gz.sha256")
  say "packed  dist/$name.tar.gz  ($(ls -lh "$dist/$name.tar.gz" | awk '{print $5}'))"
}

# ---- macOS ------------------------------------------------------------------

release_macos() {
  command -v lipo >/dev/null 2>&1 || warn "no lipo; only the $(arch_name) build is produced"
  local arch other other_arch
  arch=$(arch_name)
  case "$arch" in arm64) other_arch=x86_64 ;; x86_64) other_arch=arm64 ;; *) die "unknown arch $(uname -m)" ;; esac
  other=$(arch_triple "$other_arch")

  say "== PDH $version for macOS $arch (host)"
  say "-- plugins (just plugins)"
  just plugins >/dev/null
  say "-- binaries (cargo build --release --locked)"
  cargo_release

  local host_stage="$dist/pdh-$version-macos-$arch"
  say "-- staging dist/pdh-$version-macos-$arch"
  rm -rf "${dist:?}/pdh-$version-macos-"* 2>/dev/null || true
  stage "$host_stage" "$arch"
  sign_and_notarize "pdh-$version-macos-$arch"
  pack "pdh-$version-macos-$arch"

  if [ "$universal" = "0" ]; then
    say "universal skipped (PDH_RELEASE_UNIVERSAL=0)"
    return 0
  fi
  if ! command -v lipo >/dev/null 2>&1; then
    say "universal skipped (no lipo)"
    return 0
  fi

  say "-- cross-building $other_arch ($other) for the universal build"
  # The other architecture's std; leave the toolchain itself alone.
  if ! rustup target list --installed 2>/dev/null | grep -qx "$other"; then
    rustup target add "$other" || { warn "rustup target add $other failed; skipping universal"; return 0; }
  fi
  # A cross build can fail (a dependency without a prebuilt artifact for the
  # other arch, Zig, the Metal toolchain); the host release above stands.
  if ! cargo_release "$other" >"$dist/.$other.log" 2>&1; then
    warn "the $other_arch build failed; shipping macOS $arch only (log: dist/.$other.log)"
    tail -n 20 "$dist/.$other.log" >&2
    return 0
  fi
  rm -f "$dist/.$other.log"

  local uni_stage="$dist/pdh-$version-macos-universal" plugin bin
  say "-- staging dist/pdh-$version-macos-universal (lipo -create)"
  stage "$uni_stage" universal
  for entry in "${packages[@]}"; do
    bin=${entry##*:}
    lipo -create "target/release/$bin" "target/$other/release/$bin" -output "$uni_stage/bin/$bin" \
      || { warn "lipo failed on $bin; skipping universal"; rm -rf "$uni_stage"; return 0; }
  done
  # The WASM plugins are the same on both architectures; only the process
  # plugins' native binaries get merged.
  for plugin in "${proc_plugins[@]}"; do
    lipo -create "target/release/$plugin" "target/$other/release/$plugin" -output "$uni_stage/plugins-dist/$plugin/$plugin" \
      || { warn "lipo failed on proc plugin $plugin; skipping universal"; rm -rf "$uni_stage"; return 0; }
  done
  # Signed after lipo: a signature covers the whole universal file.
  sign_and_notarize "pdh-$version-macos-universal"
  pack "pdh-$version-macos-universal"
  say "lipo -info on the staged universal binaries:"
  for entry in "${packages[@]}"; do
    bin=${entry##*:}
    say "   $(lipo -info "$uni_stage/bin/$bin")"
  done
  for plugin in "${proc_plugins[@]}"; do
    say "   $(lipo -info "$uni_stage/plugins-dist/$plugin/$plugin")"
  done
}

# The no-web variant (docs/releasing.md): the same release with pdh, pdh-tui and
# pdh-gui built with `--features no-web`, staged as pdh-<ver>-macos-<arch>-no-web
# (and -universal-no-web) without the web-* plugins. PDH_RELEASE_NO_WEB=0 skips it.
release_no_web() {
  if [ "${PDH_RELEASE_NO_WEB:-1}" = 0 ]; then
    say "no-web variant skipped (PDH_RELEASE_NO_WEB=0)"
    return 0
  fi
  local arch other other_arch
  arch=$(arch_name)
  case "$arch" in arm64) other_arch=x86_64 ;; x86_64) other_arch=arm64 ;; *) die "unknown arch $(uname -m)" ;; esac
  other=$(arch_triple "$other_arch")
  no_web=1
  say "== PDH $version for macOS $arch, no-web variant"
  say "-- binaries (cargo build --release --locked --features no-web)"
  cargo_release
  local name="pdh-$version-macos-$arch-no-web"
  stage "$dist/$name" "$arch-no-web"
  sign_and_notarize "$name"
  pack "$name"

  # The universal variant only when the normal universal build was made.
  if [ ! -d "$dist/pdh-$version-macos-universal" ] || ! command -v lipo >/dev/null 2>&1; then
    say "universal no-web skipped (no universal build)"
    no_web=0
    return 0
  fi
  if ! cargo_release "$other" >"$dist/.$other-no-web.log" 2>&1; then
    warn "the $other_arch no-web build failed; shipping no-web $arch only (log: dist/.$other-no-web.log)"
    no_web=0
    return 0
  fi
  rm -f "$dist/.$other-no-web.log"
  local uni="pdh-$version-macos-universal-no-web" uni_stage plugin bin
  uni_stage="$dist/$uni"
  stage "$uni_stage" universal-no-web
  for entry in "${packages[@]}"; do
    bin=${entry##*:}
    lipo -create "target/release/$bin" "target/$other/release/$bin" -output "$uni_stage/bin/$bin" \
      || { warn "lipo failed on $bin; skipping universal no-web"; rm -rf "$uni_stage"; no_web=0; return 0; }
  done
  for plugin in "${proc_plugins[@]}"; do
    lipo -create "target/release/$plugin" "target/$other/release/$plugin" -output "$uni_stage/plugins-dist/$plugin/$plugin" \
      || { warn "lipo failed on proc plugin $plugin; skipping universal no-web"; rm -rf "$uni_stage"; no_web=0; return 0; }
  done
  sign_and_notarize "$uni"
  pack "$uni"
  no_web=0
}

# ---- other platforms --------------------------------------------------------

# TODO(linux): the same steps with the Linux targets (x86_64-unknown-linux-gnu,
# aarch64-unknown-linux-gnu), a Linux data directory layout and a checksum with
# sha256sum. CI compiles Linux today; nothing here packages it.
release_linux() {
  say "just release does not support Linux yet (macOS only for now)." >&2
  exit 1
}

# TODO(windows): a .zip, the GUI without GPUI, and PDH does not support Windows
# at all yet.
release_windows() {
  say "just release does not support Windows (macOS only for now)." >&2
  exit 1
}

# Packaging is the one step that still needs a person: a tag, a GitHub release
# and the uploaded checksums. CI should own it (docs/releasing.md).
publish() {
  local arch
  arch=$(arch_name)
  say "this only prints what publishing would do; it tags, pushes and uploads nothing."
  say ""
  say "  gh release create v$version \\"
  say "    dist/pdh-$version-macos-$arch.tar.gz \\"
  say "    dist/pdh-$version-macos-$arch.tar.gz.sha256 \\"
  say "    dist/pdh-$version-macos-universal.tar.gz \\"
  say "    dist/pdh-$version-macos-universal.tar.gz.sha256 \\"
  say "    --title \"PDH $version\" --draft"
  say ""
  say "CI publishes for real: GitHub Actions → Release (.github/workflows/release.yml),"
  say "signed and notarized when the Apple secrets are set (docs/releasing.md)."
  say "Still missing: a .app bundle for the GUI."
  exit 1
}

case "$(uname -s)" in
  Darwin) ;;
  Linux) release_linux ;;
  MINGW* | MSYS* | CYGWIN*) release_windows ;;
  *) say "just release does not support $(uname -s) (macOS only for now)." >&2; exit 1 ;;
esac

# `just release-publish [version]` prints the gh command instead of running it.
if [ "${1:-}" = "--print-publish" ]; then
  shift
  resolve_version "${1:-}"
  publish
fi

# Changesets are applied before a release (`just version`), never left over.
pending=$(find .changes -maxdepth 1 -name '*.md' ! -name README.md 2>/dev/null | sort)
[ -z "$pending" ] || die "pending changesets: run \`just version\`, commit, then release ($(echo $pending))"

resolve_version "${1:-}"
mkdir -p "$dist"

if [ -n "$identity" ]; then
  say "signing with APPLE_SIGNING_IDENTITY$([ "$notarize" = 0 ] && echo ", no notarization" || echo ", then notarizing")"
else
  say "unsigned build (set APPLE_SIGNING_IDENTITY to sign; docs/releasing.md)"
fi

release_macos
if [ "$(uname -s)" = Darwin ]; then release_no_web; fi

say ""
say "== dist/"
ls -lh "$dist" | grep -v '^total'
say ""
say "verify with:  cd dist && shasum -c pdh-$version-macos-*.sha256"

#!/usr/bin/env bash
# Builds the macOS release tarballs for PDH.
#
#   just release             # version from Cargo.toml, host arch + universal
#   just release 0.2.0       # the same build, named 0.2.0
#   PDH_RELEASE_UNIVERSAL=0 just release
#
# The same work in phases, which the release workflow runs on separate runners:
#
#   scripts/release.sh plugins              # just plugins (plugins-dist/)
#   scripts/release.sh build arm64|x86_64   # that arch's binaries, both variants,
#                                           # into target/release-bins/<arch>/<variant>/
#   scripts/release.sh package [version]    # stage, sign, notarize, pack from those
#
# What it does: builds the plugins (`just plugins`, so plugins-dist is fresh),
# the `pdh` binary, the TUI, the GUI and the native process plugins with
# `--release --locked`, stages them with the data directories a release needs
# (profiles/, agents/, pipelines/, catalog/, skills/, README, LICENSE) and packs
# dist/pdh-<version>-macos-<arch>.tar.gz plus its .sha256. With lipo it then
# cross-builds the other architecture, merges every native binary into a
# universal one and packs dist/pdh-<version>-macos-universal.tar.gz the same way.
# It also builds a PDH.app from each staged release and packs it into the release's
# .dmg, with an /Applications link.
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
# Where `build` leaves each architecture's binaries: <bins>/<arch>/<variant>/,
# variant `web` (the normal build) or `no-web`. A later build of the other
# variant overwrites target/release/, so `package` reads them from here.
bins="$root/target/release-bins"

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

# The architecture as it appears in file names: arm64, x86_64.
arch_name() { case "$(uname -m)" in arm64 | aarch64) echo arm64 ;; *) uname -m ;; esac; }

# The rust target triple for an architecture name.
arch_triple() { case "$1" in arm64) echo aarch64-apple-darwin ;; x86_64) echo x86_64-apple-darwin ;; esac; }

# One `cargo build --release --locked` per variant, so cargo builds every
# package in parallel, plus `--target <triple>` while cross-building.
# Every release `pdh` is built without self-hosting (ADR 0043): it has no PDH
# source to improve. With no_web=1 only the three host binaries are rebuilt;
# the process plugins are the same in both variants. The clients don't depend
# on pdh-daemon, so its features change nothing else.
cargo_release() {
  local target=${1:-} entry args=()
  local features=pdh-daemon/no-selfhost
  for entry in "${packages[@]}"; do
    case "${no_web:-0}:${entry%%:*}" in
      1:pdh-daemon | 1:pdh-tui | 1:pdh-gui | 0:*) args+=(-p "${entry%%:*}" --bin "${entry##*:}") ;;
    esac
  done
  [ "${no_web:-0}" != 1 ] || features=pdh-daemon/no-web,pdh-daemon/no-selfhost,pdh-tui/no-web,pdh-gui/no-web
  if [ -n "$target" ]; then
    cargo build --release --locked --target "$target" "${args[@]}" --features "$features"
  else
    cargo build --release --locked "${args[@]}" --features "$features"
  fi
}

# Builds <arch>'s binaries (natively, or cross) and copies them into
# <bins>/<arch>/web/ and, unless PDH_RELEASE_NO_WEB=0, <bins>/<arch>/no-web/.
build_arch() {
  local arch=$1 triple from entry bin web nweb
  triple=$(arch_triple "$arch")
  [ -n "$triple" ] || die "unknown arch $arch (arm64 or x86_64)"
  web="${bins:?}/${arch:?}/web"
  nweb="${bins:?}/${arch:?}/no-web"
  if [ "$arch" = "$(arch_name)" ]; then
    from="target/release"
    triple=
  else
    from="target/$triple/release"
    # The other architecture's std; leave the toolchain itself alone.
    if ! rustup target list --installed 2>/dev/null | grep -qx "$triple"; then
      rustup target add "$triple"
    fi
  fi
  say "-- binaries for $arch (cargo build --release --locked${triple:+ --target $triple})"
  no_web=0
  cargo_release "$triple"
  rm -rf "$web" && mkdir -p "$web"
  for entry in "${packages[@]}"; do cp "$from/${entry##*:}" "$web/"; done
  rm -rf "$nweb"
  if [ "${PDH_RELEASE_NO_WEB:-1}" = 0 ]; then
    say "no-web variant skipped (PDH_RELEASE_NO_WEB=0)"
    return 0
  fi
  say "-- binaries for $arch, no-web variant (--features no-web)"
  no_web=1
  cargo_release "$triple"
  no_web=0
  mkdir -p "$nweb"
  for entry in "${packages[@]}"; do
    bin=${entry##*:}
    case "$bin" in
      pdh | pdh-tui | pdh-gui) cp "$from/$bin" "$nweb/" ;;
      *) cp "$web/$bin" "$nweb/" ;;
    esac
  done
}

# The version in the root Cargo.toml ([workspace.package] version), spaces trimmed.
workspace_version() {
  sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -n 1 | tr -d '[:space:]'
}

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

# Stage the packaged tree <dir> for <arch label> from the binaries in
# <bin dir> (no_web=1: the no-web variant). plugins-dist/ must be built.
stage() {
  local out=${1:?} arch=$2 from=$3 file bin plugin
  [ -d plugins-dist ] || die "no plugins-dist/: run \`scripts/release.sh plugins\` first"
  rm -rf "$out"
  mkdir -p "$out/bin" "$out/plugins-dist"
  for entry in "${packages[@]}"; do
    bin=${entry##*:}
    cp "$from/$bin" "$out/bin/"
  done
  cp -R plugins-dist/. "$out/plugins-dist/"
  # The process plugins' binaries come from this build, whichever machine
  # built plugins-dist/.
  for plugin in "${proc_plugins[@]}"; do
    cp "$from/$plugin" "$out/plugins-dist/$plugin/$plugin"
    chmod +x "$out/plugins-dist/$plugin/$plugin"
  done
  chmod +x "$out"/bin/*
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

The .dmg of this release holds PDH.app: drag it to Applications. Its command-line tools are \`PDH.app/Contents/MacOS/pdh\` and \`pdh-tui\` (link them onto your PATH). It reads its data from \`PDH.app/Contents/Resources\`, after \$PDH_HOME's.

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

# Builds dist/app-<name>/PDH.app from the staged dist/<name>/ (scripts/macos/make-app.sh)
# beside an /Applications symlink: what the .dmg holds. The version is Cargo.toml's,
# what the binaries report, whatever the release is named.
build_app() {
  local name=${1:?} out="$dist/app-$1"
  say "-- dist/app-$name/PDH.app"
  rm -rf "$out" && mkdir -p "$out"
  bash "$root/scripts/macos/make-app.sh" "$dist/$name" "$out/PDH.app" "$(workspace_version)"
  ln -s /Applications "$out/Applications"
}

# Signs the staged dist/<name>/ and, inside out, dist/app-<name>/PDH.app.
# Nothing without APPLE_SIGNING_IDENTITY.
sign_release() {
  local name=${1:?}
  [ -n "$identity" ] || return 0
  say "-- signing dist/$name and dist/app-$name/PDH.app"
  APPLE_SIGNING_IDENTITY="$identity" bash "$root/scripts/sign.sh" "$dist/$name" "$dist/app-$name/PDH.app"
}

# dist/app-<name>/ (PDH.app + Applications) as <name>.dmg, signed.
make_dmg() {
  local name=${1:?} dmg="$dist/$1.dmg" try
  say "-- dist/$name.dmg"
  rm -f "$dmg" "$dmg.sha256"
  for try in 1 2 3; do
    if hdiutil create -quiet -volname "PDH $version" -srcfolder "$dist/app-$name" -format UDZO -ov "$dmg"; then break; fi
    [ "$try" -lt 3 ] || die "hdiutil create failed for $dmg"
    sleep 5
  done
  APPLE_SIGNING_IDENTITY="$identity" bash "$root/scripts/sign.sh" "$dmg"
}

# Notarizes (and, for a .app or .dmg, staples) every path at once: each waits
# minutes on Apple's service, not on this machine. Dies if any fails.
notarize_all() {
  local i failed=0 paths=("$@") pids=() logs=()
  for i in "${!paths[@]}"; do
    logs[i]="$dist/.notarize-$i.log"
    say "-- notarizing ${paths[$i]#"$dist"/}"
    PDH_NOTARIZE_REQUIRED=1 bash "$root/scripts/notarize.sh" "${paths[$i]}" >"${logs[$i]}" 2>&1 &
    pids+=("$!")
  done
  for i in "${!pids[@]}"; do
    if wait "${pids[$i]}"; then
      sed 's/^/   /' "${logs[$i]}"
      rm -f "${logs[$i]}"
    else
      warn "notarizing ${paths[$i]#"$dist"/} failed (log: ${logs[$i]#"$root"/}):"
      cat "${logs[$i]}" >&2
      failed=1
    fi
  done
  [ "$failed" = 0 ] || die "notarization failed"
}

# With signing and notarization on: notarizes and staples each PDH.app, puts
# it in its .dmg (next to the Applications link), then notarizes and staples
# the .dmgs and writes their .sha256. The notary checks every binary inside,
# so the tarballs packed next from the same signed files hold notarized binaries.
notarize_release() {
  local name apps=() dmgs=()
  [ -n "$identity" ] || return 0
  if [ "$notarize" = 0 ]; then
    say "notarization and .dmg skipped (PDH_NOTARIZE=0 or an ad-hoc identity)"
    return 0
  fi
  for name in "$@"; do apps+=("$dist/app-$name/PDH.app"); done
  notarize_all "${apps[@]}"
  for name in "$@"; do make_dmg "$name"; dmgs+=("$dist/$name.dmg"); done
  notarize_all "${dmgs[@]}"
  for name in "$@"; do
    (cd "$dist" && shasum -a 256 "$name.dmg" >"$name.dmg.sha256")
    say "packed  dist/$name.dmg  ($(ls -lh "$dist/$name.dmg" | awk '{print $5}'))"
  done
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

# Stages the universal tree <name> for <variant> (web|no-web; <suffix> for its
# label) by lipo-merging both architectures' binaries. Returns 1, with a
# warning, when lipo fails.
stage_universal() {
  local name=$1 variant=$2 suffix=${3:-} a b bin plugin out
  out="${dist:?}/${name:?}"
  a="$bins/arm64/$variant"
  b="$bins/x86_64/$variant"
  stage "$out" "universal$suffix" "$a"
  for entry in "${packages[@]}"; do
    bin=${entry##*:}
    lipo -create "$a/$bin" "$b/$bin" -output "$out/bin/$bin" \
      || { warn "lipo failed on $bin; skipping $name"; rm -rf "$out"; return 1; }
  done
  # The WASM plugins are the same on both architectures; only the process
  # plugins' native binaries get merged.
  for plugin in "${proc_plugins[@]}"; do
    lipo -create "$a/$plugin" "$b/$plugin" -output "$out/plugins-dist/$plugin/$plugin" \
      || { warn "lipo failed on proc plugin $plugin; skipping $name"; rm -rf "$out"; return 1; }
  done
  say "lipo -info on the staged universal binaries:"
  for entry in "${packages[@]}"; do
    say "   $(lipo -info "$out/bin/${entry##*:}")"
  done
  for plugin in "${proc_plugins[@]}"; do
    say "   $(lipo -info "$out/plugins-dist/$plugin/$plugin")"
  done
}

# Stages, signs, notarizes and packs every tarball (and .dmg) from the
# binaries `build` left in <bins>: the host arch's, and a universal one when
# both architectures were built; for each, the no-web variant too when it was
# built (docs/releasing.md), without the web-* plugins.
package_macos() {
  local arch variant name suffix names=()
  arch=$(arch_name)
  [ -d "$bins/$arch/web" ] || die "no $arch binaries in target/release-bins: run \`scripts/release.sh build $arch\` first"
  rm -rf "${dist:?}/pdh-$version-macos-"* 2>/dev/null || true
  rm -rf "${dist:?}/app-pdh-$version-macos-"* 2>/dev/null || true
  for variant in web no-web; do
    if [ ! -d "$bins/$arch/$variant" ]; then
      say "$variant variant skipped (not built)"
      continue
    fi
    no_web=0
    suffix=
    if [ "$variant" = no-web ]; then
      no_web=1
      suffix=-no-web
    fi
    name="pdh-$version-macos-$arch$suffix"
    say "-- staging dist/$name"
    stage "$dist/$name" "$arch$suffix" "$bins/$arch/$variant"
    names+=("$name")
    if [ "$universal" = 0 ]; then
      say "universal$suffix skipped (PDH_RELEASE_UNIVERSAL=0)"
    elif ! command -v lipo >/dev/null 2>&1; then
      say "universal$suffix skipped (no lipo)"
    elif [ ! -d "$bins/arm64/$variant" ] || [ ! -d "$bins/x86_64/$variant" ]; then
      say "universal$suffix skipped (only one architecture built)"
    else
      name="pdh-$version-macos-universal$suffix"
      say "-- staging dist/$name (lipo -create)"
      if stage_universal "$name" "$variant" "$suffix"; then names+=("$name"); fi
    fi
  done
  no_web=0
  # Signed after lipo: a signature covers the whole universal file.
  for name in "${names[@]}"; do build_app "$name"; sign_release "$name"; done
  notarize_release "${names[@]}"
  for name in "${names[@]}"; do pack "$name"; done
}

# Everything on this machine: plugins, the host arch, the other arch (cross;
# a failure there is a warning, the host release stands), then package.
release_macos() {
  local arch other_arch
  arch=$(arch_name)
  case "$arch" in arm64) other_arch=x86_64 ;; x86_64) other_arch=arm64 ;; *) die "unknown arch $(uname -m)" ;; esac
  say "== PDH $version for macOS $arch (host)"
  say "-- plugins (just plugins)"
  just plugins >/dev/null
  build_arch "$arch"
  rm -rf "${bins:?}/${other_arch:?}"
  if [ "$universal" = 0 ]; then
    say "universal skipped (PDH_RELEASE_UNIVERSAL=0)"
  elif ! command -v lipo >/dev/null 2>&1; then
    warn "no lipo; only the $arch build is produced"
  else
    say "-- cross-building $other_arch for the universal build"
    # A cross build can fail (a dependency without a prebuilt artifact for the
    # other arch, Zig, the Metal toolchain); the host release stands.
    if ! (build_arch "$other_arch") >"$dist/.$other_arch.log" 2>&1; then
      warn "the $other_arch build failed; shipping macOS $arch only (log: dist/.$other_arch.log)"
      tail -n 20 "$dist/.$other_arch.log" >&2
      rm -rf "${bins:?}/${other_arch:?}"
    else
      rm -f "$dist/.$other_arch.log"
    fi
  fi
  package_macos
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
  say "    dist/pdh-$version-macos-*.dmg dist/pdh-$version-macos-*.dmg.sha256 \\"
  exit 1
}

case "$(uname -s)" in
  Darwin) ;;
  Linux) [ "${1:-}" = plugins ] || release_linux ;;
  MINGW* | MSYS* | CYGWIN*) release_windows ;;
  *) say "just release does not support $(uname -s) (macOS only for now)." >&2; exit 1 ;;
esac

# `just release-publish [version]` prints the gh command instead of running it.
if [ "${1:-}" = "--print-publish" ]; then
  shift
  resolve_version "${1:-}"
  publish
fi

phase=all
case "${1:-}" in
  plugins)
    just plugins
    exit 0
    ;;
  build)
    [ $# -eq 2 ] || die "usage: scripts/release.sh build arm64|x86_64"
    build_arch "$2"
    exit 0
    ;;
  package)
    shift
    phase=package
    ;;
esac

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

if [ "$phase" = package ]; then package_macos; else release_macos; fi

say ""
say "== dist/"
ls -lh "$dist" | grep -v '^total'
say ""
say "verify with:  cd dist && shasum -c pdh-$version-macos-*.sha256"

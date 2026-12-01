#!/usr/bin/env bash
# One-time setup for developing PDH on macOS.
#
#   just init              # or: bash scripts/init.sh
#
# Checks every tool that building, testing and running PDH needs, installs the
# ones it can (rustup, the toolchain pinned in rust-toolchain.toml, cargo-nextest,
# zig and jq through Homebrew, wasi-sdk 24 through scripts/wasi-sdk.sh) and prints
# one `ok <tool> <version>` line per tool, so a re-run is a no-op once everything
# is in place. It never uses sudo and never prompts.
#
# Linux and Windows are not supported yet (see init_linux / init_windows below).
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

warnings=""

say()  { printf '%s\n' "$*"; }
ok()   { printf 'ok    %-14s %s\n' "$1" "${2:-}"; }
inst() { printf 'inst  %-14s %s\n' "$1" "$2"; }
info() { printf 'info  %-14s %s\n' "$1" "${2:-}"; }
warn() { printf 'warn  %-14s %s\n' " " "$*" >&2; warnings="$warnings  - $*"$'\n'; }
die()  { printf 'error %s\n' "$*" >&2; exit 1; }

have() { command -v "$1" >/dev/null 2>&1; }

# A rust-toolchain.toml key, a list: `components = ["rustfmt", "clippy"]`.
toolchain_list() { sed -n "s/^$1 *= *\[\(.*\)\]/\1/p" rust-toolchain.toml | tr -d '"' | tr ',' ' '; }
toolchain_value() { sed -n "s/^$1 *= *\"\(.*\)\"/\1/p" rust-toolchain.toml | head -n 1; }

# ---- the tools --------------------------------------------------------------

ensure_xcode_clt() {
  if xcode-select -p >/dev/null 2>&1; then
    ok xcode-select "$(xcode-select -p)"
    return 0
  fi
  printf 'error %-14s %s\n' "xcode-select" "the Xcode Command Line Tools are missing" >&2
  say "      install them with:  xcode-select --install"
  say "      then run just init again"
  return 1
}

# The GUI compiles its shaders with `xcrun metal` (gpui's build.rs), which full
# Xcode provides; a missing Metal toolchain does not stop the builds below, so
# this only warns. Xcode 16+ downloads that component separately.
ensure_metal() {
  metal=$(xcrun -sdk macosx -f metal 2>/dev/null) && [ -n "$metal" ] || metal=""
  if [ -n "$metal" ]; then
    case "$metal" in
      *Metal.xctoolchain*) ok xcode "Xcode $(xcodebuild -version 2>/dev/null | head -n 1 | awk '{print $2}'), Metal toolchain" ;;
      *) ok xcode "$metal" ;;
    esac
    return 0
  fi
  if [ -d "/Applications/Xcode.app" ]; then
    warn "the Metal toolchain is missing (the GUI compiles shaders with 'xcrun metal')"
    say "      install it with:  xcodebuild -downloadComponent MetalToolchain"
  else
    warn "full Xcode is missing (the GUI compiles shaders with 'xcrun metal')"
    say "      install Xcode from the App Store, then:  xcodebuild -downloadComponent MetalToolchain"
  fi
  say "      the daemon, the TUI and the CLI build without it"
}

ensure_rustup() {
  if have rustup; then
    ok rustup "$(rustup --version 2>/dev/null | head -n 1 | awk '{print $2}')"
    return 0
  fi
  have curl || { warn "rustup is missing and curl is missing, so it cannot be installed"; return 0; }
  inst rustup "the official installer (https://sh.rustup.rs), no default toolchain"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain none
  # shellcheck disable=SC1091
  [ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
  export PATH="$HOME/.cargo/bin:$PATH"
  if have rustup; then
    ok rustup "$(rustup --version 2>/dev/null | head -n 1 | awk '{print $2}')"
  else
    warn "rustup is still not on PATH after installing it (~/.cargo/env)"
  fi
}

# rust-toolchain.toml pins the channel, its components and wasm32-wasip2; rustup
# picks the file up because we run it from the repository root. Install only
# what is missing.
ensure_toolchain() {
  channel=$(toolchain_value channel)
  if [ -z "$channel" ]; then
    warn "rust-toolchain.toml has no channel"
    return 0
  fi
  active=$(rustup show active-toolchain 2>/dev/null | head -n 1) || active=""
  case "$active" in
    "$channel"-*) ok toolchain "$active" ;;
    *)
      inst toolchain "rustup toolchain install (rust-toolchain.toml: $channel)"
      rustup toolchain install
      active=$(rustup show active-toolchain 2>/dev/null | head -n 1) || active=""
      case "$active" in
        "$channel"-*) ok toolchain "$active" ;;
        *) warn "the $channel toolchain is not active (rustup show active-toolchain: '${active:-none}')"; return 0 ;;
      esac
      ;;
  esac

  # rustup names components `<name>-<host>` (rustfmt-aarch64-apple-darwin).
  host=$(rustc -vV 2>/dev/null | sed -n 's/^host: //p') || host=""
  installed=$(rustup component list --installed 2>/dev/null | sed "s/-$host\$//" | tr '\n' ' ') || installed=" "
  for component in $(toolchain_list components); do
    case " $installed " in
      *" $component "*) ok "$component" "component ($channel)" ;;
      *)
        inst "$component" "rustup component add $component"
        rustup component add "$component"
        ok "$component" "component ($channel)"
        ;;
    esac
  done

  targets=$(rustup target list --installed 2>/dev/null | tr '\n' ' ') || targets=" "
  for target in $(toolchain_list targets); do
    case " $targets " in
      *" $target "*) ok "$target" "target ($channel)" ;;
      *)
        inst "$target" "rustup target add $target"
        rustup target add "$target"
        ok "$target" "target ($channel)"
        ;;
    esac
  done
}

ensure_cargo() {
  if have cargo; then
    ok cargo "$(cargo --version 2>/dev/null | awk '{print $2}')"
    return 0
  fi
  warn "cargo is missing (it comes with the rustup toolchain above)"
}

ensure_nextest() {
  if have cargo-nextest; then
    ok cargo-nextest "$(cargo nextest --version 2>/dev/null | sed -n 's/^cargo-nextest //p')"
    return 0
  fi
  inst cargo-nextest "cargo install --locked cargo-nextest (a few minutes)"
  cargo install --locked cargo-nextest
  ok cargo-nextest "$(cargo nextest --version 2>/dev/null | sed -n 's/^cargo-nextest //p')"
}

# `just` runs this, so it is present by definition; checked for completeness.
ensure_just() {
  if have just; then
    ok just "$(just --version 2>/dev/null | awk '{print $2}')"
    return 0
  fi
  warn "just is missing (it runs this recipe: https://github.com/casey/just)"
}

# The GUI and the TUI draw shell output with libghostty-vt, which pdh-vt builds
# with Zig; CI pins 0.15.2.
ensure_zig() {
  if have zig; then
    version=$(zig version 2>/dev/null) || version=unknown
    case "$version" in
      0.15.*) ok zig "$version" ;;
      *)
        warn "zig $version is not 0.15.x (pdh-vt builds libghostty-vt with Zig 0.15; CI pins 0.15.2)"
        say "      get 0.15 from https://ziglang.org/download, or 'brew upgrade zig'"
        ;;
    esac
    return 0
  fi
  if have brew; then
    inst zig "brew install zig (0.15.x)"
    brew install zig
    version=$(zig version 2>/dev/null) || version=unknown
    ok zig "$version"
    case "$version" in 0.15.*) ;; *) warn "brew installed zig $version, not 0.15.x";; esac
    return 0
  fi
  warn "zig is missing (the GUI's terminal needs it: pdh-vt builds libghostty-vt)"
  say "      install Zig 0.15 from https://ziglang.org/download"
}

# A tool that Homebrew can install: check, then install if missing.
ensure_pkg() {
  local tool=$1 package=${2:-$1}
  if have "$tool"; then
    ok "$tool" "$("$tool" --version 2>/dev/null | head -n 1)"
    return 0
  fi
  if have brew; then
    inst "$tool" "brew install $package"
    brew install "$package"
    ok "$tool" "$("$tool" --version 2>/dev/null | head -n 1)"
    return 0
  fi
  warn "$tool is missing and Homebrew is not installed to fetch it"
  say "      install Homebrew (https://brew.sh), then run just init again"
}

# scripts/wasi-sdk.sh pins the C toolchain rquickjs-sys compiles QuickJS with;
# it fetches wasi-sdk 24.0 once and is a no-op afterwards.
ensure_wasi_sdk() {
  if sh scripts/wasi-sdk.sh >/dev/null; then
    ok wasi-sdk "24.0 (scripts/wasi-sdk.sh, plugins/.wasi-sdk/sdk)"
  else
    warn "scripts/wasi-sdk.sh failed (the code-mode plugin needs wasi-sdk 24.0)"
  fi
}

# Used by the coding profile: Claude on your plan runs through `claude -p`.
# Information only; PDH runs with other providers too.
ensure_claude() {
  if have claude; then
    info claude "$(claude --version 2>/dev/null | head -n 1) (coding profile default, on your plan)"
  else
    info claude "not installed (the coding profile falls back to Command Code)"
  fi
}

# ---- platforms --------------------------------------------------------------

init_macos() {
  say "PDH development setup: $(sw_vers -productName) $(sw_vers -productVersion), $(uname -m)"
  say ""
  ensure_xcode_clt || die "install the Xcode Command Line Tools, then run just init again"
  ensure_metal
  ensure_rustup
  ensure_toolchain
  ensure_cargo
  ensure_nextest
  ensure_just
  ensure_zig
  ensure_pkg jq
  ensure_pkg python3
  ensure_pkg git
  ensure_pkg curl
  ensure_wasi_sdk
  ensure_claude
}

# TODO(linux): apt/dnf or a distro-agnostic path for the same steps, minus Xcode:
# the Rust toolchain and wasm32-wasip2 from rust-toolchain.toml, cargo-nextest,
# just, jq, python3, git, curl and scripts/wasi-sdk.sh (which already pins a
# Linux wasi-sdk). The GUI does not build on Linux (pdh-vt falls back to vt100
# and gpui is macOS-only), so the terminal and the daemon come first. CI builds
# Linux already (.github/workflows/ci.yml); this script does not support it yet.
init_linux() {
  say "PDH development setup does not support Linux yet (macOS only for now)." >&2
  say "The workspace compiles on Linux in CI (cargo check / just test), using the" >&2
  say "tools a distro provides: rustup with rust-toolchain.toml, just, cargo-nextest," >&2
  say "jq, python3, git, curl, and 'sh scripts/wasi-sdk.sh' for the plugins." >&2
  exit 1
}

# TODO(windows): the same steps once PDH supports Windows at all. Nothing here
# is expected to work: the plugin host, the daemon's sockets and the GUI are
# macOS/Linux only (no Windows work yet, see CLAUDE.md).
init_windows() {
  say "PDH development setup does not support Windows (macOS only for now)." >&2
  exit 1
}

# ---- summary ----------------------------------------------------------------

summary() {
  say ""
  if [ -n "$warnings" ]; then
    say "Done, with warnings:"
    printf '%s' "$warnings"
    say ""
  else
    say "Everything is in place."
    say ""
  fi
  say "Next:"
  say "  just build          # plugins, daemon, GUI and TUI"
  say "  just test           # workspace and plugin tests (cargo nextest)"
  say "  just dev            # the agent on the sample repo, no API key needed"
  say "  just release        # the release tarballs (docs/releasing.md)"
}

case "$(uname -s)" in
  Darwin)
    init_macos
    summary
    ;;
  Linux)
    init_linux
    ;;
  MINGW* | MSYS* | CYGWIN*)
    init_windows
    ;;
  *)
    say "PDH development setup does not support $(uname -s) (macOS only for now)." >&2
    exit 1
    ;;
esac

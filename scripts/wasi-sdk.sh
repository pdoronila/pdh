#!/bin/sh
# Pins the C toolchain `rquickjs-sys` (plugins/code-mode) compiles QuickJS
# with (ADR 0030, decision 1). Fetches wasi-sdk 24.0 for this machine once,
# checks its sha256, unpacks it into $PDH_HOME/toolchains/wasi-sdk-24.0 and
# points plugins/.wasi-sdk/sdk at it; plugins/.cargo/config.toml sets
# WASI_SDK to that link, so rquickjs-sys never downloads an SDK itself.
# A no-op once both are in place. Run it from anywhere before building
# plugins/. A WASI_SDK you set yourself wins (cargo's [env] only fills it in
# when unset), and then nothing is fetched.
set -eu

version=24.0
root=$(cd "$(dirname "$0")/.." && pwd)
home=${PDH_HOME:-$HOME/.pdh}
sdk="$home/toolchains/wasi-sdk-$version"
link_dir="$root/plugins/.wasi-sdk"
link="$link_dir/sdk"

ensure_link() {
  mkdir -p "$link_dir"
  if [ -L "$link" ] && [ "$(readlink "$link")" = "$1" ]; then return 0; fi
  ln -sfn "$1" "$link"
}

if [ -n "${WASI_SDK:-}" ]; then
  # The user's own SDK: cargo passes it through; keep the link usable too.
  ensure_link "$WASI_SDK"
  exit 0
fi

# Already installed (the unpacked tree is moved into place in one rename, so
# a present bin/clang means a whole SDK). A tarball left in toolchains/ with
# the right sha256 is used instead of fetching.
if [ -x "$sdk/bin/clang" ]; then
  ensure_link "$sdk"
  exit 0
fi

# The asset names and the URL are the ones rquickjs-sys 0.14's build.rs uses.
case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) suffix=arm64-macos; sum=aeae999396d5f5caa5ce419f52e83c35869d5fd21d40af80acba2c80f51b0b3a ;;
  Darwin-x86_64) suffix=x86_64-macos; sum=4bfc274ae8b68c771dd93e32ad4bd695336ca46b585beb3b1260e5602dbc11a2 ;;
  Linux-aarch64 | Linux-arm64) suffix=arm64-linux; sum=ae6c1417ea161e54bc54c0a168976af57a0c6e53078857886057a71a0d928646 ;;
  Linux-x86_64) suffix=x86_64-linux; sum=c6c38aab56e5de88adf6c1ebc9c3ae8da72f88ec2b656fb024eda8d4167a0bc5 ;;
  *)
    echo "wasi-sdk.sh: no pinned wasi-sdk $version for $(uname -s) $(uname -m); set WASI_SDK to a wasi-sdk-$version directory" >&2
    exit 1
    ;;
esac

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

mkdir -p "$home/toolchains"
# One installer at a time (parallel test processes all call this script).
lock="$home/toolchains/.wasi-sdk-$version.lock"
waited=0
until mkdir "$lock" 2>/dev/null; do
  if [ -x "$sdk/bin/clang" ]; then ensure_link "$sdk"; exit 0; fi
  waited=$((waited + 1))
  if [ "$waited" -gt 900 ]; then
    echo "wasi-sdk.sh: $lock has been held for 15 minutes; remove it if no install is running" >&2
    exit 1
  fi
  sleep 1
done
trap 'rm -rf "$lock" "$sdk.tmp.$$"' EXIT

if [ ! -x "$sdk/bin/clang" ]; then
  tarball="$home/toolchains/wasi-sdk-$version-$suffix.tar.gz"
  if [ ! -f "$tarball" ] || [ "$(sha256 "$tarball")" != "$sum" ]; then
    url="https://github.com/WebAssembly/wasi-sdk/releases/download/wasi-sdk-${version%%.*}/wasi-sdk-$version-$suffix.tar.gz"
    echo "wasi-sdk.sh: fetching $url" >&2
    curl --fail --location --silent --show-error -o "$tarball.part" "$url"
    got=$(sha256 "$tarball.part")
    if [ "$got" != "$sum" ]; then
      rm -f "$tarball.part"
      echo "wasi-sdk.sh: checksum mismatch for $url (got $got, want $sum)" >&2
      exit 1
    fi
    mv "$tarball.part" "$tarball"
  fi
  rm -rf "$sdk.tmp.$$" && mkdir -p "$sdk.tmp.$$"
  tar -xzf "$tarball" -C "$sdk.tmp.$$" --strip-components 1
  rm -rf "$sdk"
  mv "$sdk.tmp.$$" "$sdk"
  rm -f "$tarball"
fi
ensure_link "$sdk"

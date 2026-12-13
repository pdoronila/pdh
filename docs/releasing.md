# Releasing PDH

macOS only for now (Apple silicon and Intel, separately and as one universal build). Linux compiles
in CI but nothing packages it yet, and there is no Windows work.

```sh
just release                 # the version in Cargo.toml, host arch plus universal
just release 0.2.0           # the same build, named 0.2.0
PDH_RELEASE_UNIVERSAL=0 just release     # skip the universal build (no cross build)
PDH_RELEASE_NO_WEB=0 just release        # skip the no-web variant (below)
APPLE_SIGNING_IDENTITY="Developer ID Application: …" just release   # signed + notarized (below)
```

`scripts/release.sh` is what the recipe runs; it does everything below in one
go and is safe to re-run (it cleans its own staging directories first). The same
work also runs in phases, which the release workflow spreads over runners:

```sh
scripts/release.sh plugins              # just plugins: plugins-dist/
scripts/release.sh build arm64          # one arch's binaries (native or cross), both variants,
scripts/release.sh build x86_64         #   copied to target/release-bins/<arch>/{web,no-web}/
scripts/release.sh package [version]    # stage, lipo, sign, .dmg, notarize, pack from those
```

Each variant is one `cargo build --release --locked` of every shipped binary (`pdh` with
`--features pdh-daemon/no-selfhost`), so cargo builds the packages in parallel. `package`
notarizes all the `.dmg`s at once.

## Versions and changesets

Branches don't bump versions; they add changesets (`.changes/<name>.md`, one
`<target>: patch|minor|major` per line of front matter, then a changelog line).
CI (`just changes-check`, i.e. `python3 scripts/version.py check`) fails a pull
request that changes shipped code without one. A release then goes:

```sh
just changes                 # what is pending and the level each target gets
just version                 # bump every target, refresh Cargo.lock files, prepend CHANGELOG.md, delete the changesets
git commit -am "Release 0.2.0"   # `just version` prints the exact command
just release
```

`just release` refuses while `.changes/` still holds changesets. `just bump <level> [target]`
bumps one target by hand (with its lock file).

## What it does

1. Builds the plugins with `just plugins`, so `./plugins-dist` is fresh: the WASM components and the
   native process plugins.
2. Builds with `cargo build --release --locked`, one `-p`/`--bin` at a time:
   `pdh` (crate `pdh-daemon`), `pdh-tui`, `pdh-gui`, and the process plugins `model-claude-sdk`,
   `mcp-bridge` and `agent-cli`.
3. Stages them under `dist/pdh-<version>-macos-<arch>/`:

   | Path | What it is |
   | --- | --- |
   | `bin/pdh` | the daemon and the CLI (the GUI and the TUI are found next to it) |
   | `bin/pdh-gui`, `bin/pdh-tui` | the clients |
   | `bin/model-claude-sdk`, `bin/mcp-bridge`, `bin/agent-cli` | the native process plugins, also shipped inside `plugins-dist/` |
   | `plugins-dist/` | every plugin: WASM components with their manifests and schemas, process plugins with their binaries, script plugins as they are |
   | `profiles/`, `agents/`, `pipelines/`, `catalog/`, `skills/` | the data the daemon reads; a profile names its plugins as `../plugins-dist/<name>`, so the two travel together |
   | `README.md`, `LICENSE*`, `INSTALL.txt` | the short install note |

   Every release `pdh` is built with `--features no-selfhost` (ADR 0043): a released binary has no
   PDH source to improve, so the self-improve agent, the `selfhost` patch and native (`self.*`) and
   `pdh upgrade` are refused, and `agents/self-improve.toml`, `profiles/patches/selfhost.toml` and
   `skills/pdh-self-hosting` are left out of the staged tree. Builds from source keep them.

4. Packs `dist/pdh-<version>-macos-<arch>.tar.gz` and writes its `shasum -a 256` next to it as
   `dist/pdh-<version>-macos-<arch>.tar.gz.sha256` (paths relative to `dist/`, so `shasum -c`
   works there).
5. Unless `PDH_RELEASE_UNIVERSAL=0`: adds the other architecture's Rust target if it is missing,
   cross-builds the same packages for it, and `lipo -create`s each native binary (`bin/*` and the
   three process plugins inside `plugins-dist/`) into `dist/pdh-<version>-macos-universal/`, packed
   the same way. The WASM plugins are architecture-independent and are copied unchanged.
   If the cross build fails, that is a warning, not an error: the host tarball stands and the log
   stays in `dist/.<triple>.log`.
5b. Unless `PDH_RELEASE_NO_WEB=0` (`just release-no-web` forces it on): the **no-web variant**. It
   rebuilds `pdh`, `pdh-tui` and `pdh-gui` with `--features no-web` (`pdh` with `no-web,no-selfhost`) and stages
   `dist/pdh-<version>-macos-<arch>-no-web` (and `-universal-no-web` when the universal build was
   made), signed, notarized and packed like the others, without the `web-*` plugins in `plugins-dist/`
   and without `profiles/patches/web.toml`. In that build no web plugin is composed, the tool registry
   refuses `web.*`, Settings has no web section and `pdh --version` ends with `(no-web)`. The release
   workflow's file globs (`dist/*.tar.gz`, `*.dmg`, `*.sha256`) and its notes already cover it.
6. Only with `APPLE_SIGNING_IDENTITY` set, before each tarball is packed (so after `lipo`): signs
   every Mach-O file in the staged directory; builds the `PDH.app` from the staged tree and signs
   it inside out (every Mach-O but the main executable, then the bundle itself with `--options
   runtime`); notarizes and staples the app; builds the `.dmg` that holds the `.app` and an
   `/Applications` symlink, and signs, notarizes, staples and writes the `.sha256` of that
   `.dmg` (see "Signing and notarization"). Without it nothing here runs and the build is
   unsigned, as before.

A signed release also ships `PDH.app`, built by `scripts/macos/make-app.sh` (Info.plist with
`CFBundleIdentifier` `dev.pdh.PDH` and the release version, `PDH.icns`, `pdh-gui`, `pdh` and
`pdh-tui` in `Contents/MacOS`, the data directories `profiles/`, `plugins-dist/`, `agents/`,
`pipelines/`, `catalog/` and `skills/` in `Contents/Resources`): signed by `scripts/sign.sh` inside
out, notarized and stapled by `scripts/notarize.sh` like the `.dmg`. A daemon that runs from a
`.app` finds its data in `Contents/Resources` (`profile::bundle_resources`, `crates/pdh-daemon/src/profile.rs`):
after `$PDH_HOME`, before the working directory — the lookup that makes an app Finder can open
start with its data in place.

The version comes from `[workspace.package] version` in the root `Cargo.toml`. An argument only
renames the artifacts; if it differs from `Cargo.toml` the script warns, because the binaries keep
reporting the `Cargo.toml` version. Branches never edit versions: each change to shipped code adds a
changeset in `.changes/` (`CLAUDE.md`, Rules → Versions; the format is in `.changes/README.md`), and
`just version` turns them into the version bumps before a release (see "Versions and changesets").

The arch name is `arm64` or `x86_64` (from `uname -m`).

## Signing and notarization

A signed release has every native binary (`bin/pdh`, `bin/pdh-gui`, `bin/pdh-tui`, and the process
plugins `model-claude-sdk`, `mcp-bridge`, `agent-cli` in both `bin/` and `plugins-dist/`) signed
with a Developer ID and the hardened runtime:

```sh
codesign --force --options runtime --timestamp --sign "$APPLE_SIGNING_IDENTITY" <file>
```

`bin/pdh` also gets `scripts/macos/pdh.entitlements`:
`com.apple.security.cs.allow-unsigned-executable-memory`. Wasmtime maps compiled plugin code
writable and then makes it executable without `MAP_JIT`; under the hardened runtime the kernel kills
`pdh` for that (`CODE SIGNING: rejecting invalid page … wpmapped:1` in `log show`) the first time a
WASM plugin runs. Nothing else links wasmtime and nothing loads third-party dylibs, so the others
need no entitlements.

A `.app` is signed inside out: every Mach-O in it but the main executable, one by one, then the bundle itself, which signs the main executable (CFBundleExecutable) with the bundle's Info.plist and the hardened runtime. Each architecture's staged directory then goes into a `.dmg` that holds the `PDH.app` (with an
`/Applications` symlink beside it), which is signed, sent to Apple's notary service and
stapled along with the app itself — two submissions per variant, one for the app and one for the
`.dmg`. The service checks every binary inside, so the tarball packed next from the same files
holds notarized binaries too; only a `.dmg` or a `.app` can carry the stapled ticket, though:
for a tarball, Gatekeeper looks the ticket up online on first run.

| Script | Recipe | What it does |
| --- | --- | --- |
| `scripts/sign.sh [paths]` | `just sign [paths]` | signs every Mach-O file in the paths (default: every `dist/pdh-*-macos-*/`), a `.dmg`, or a `.app` (signed inside out: every Mach-O but the main executable, one by one, then the bundle itself); identity `-` signs ad-hoc for testing; no `APPLE_SIGNING_IDENTITY`: does nothing |
| `scripts/macos/make-app.sh <staged> <out>.app <version>` | (`scripts/release.sh`) | builds `PDH.app` from a staged release directory: Info.plist, icon, the three binaries in `Contents/MacOS`, the data directories in `Contents/Resources` |
| `scripts/notarize.sh <path>` | `just notarize <path>` | `xcrun notarytool submit --wait` (a directory or a binary is zipped first); prints `notarytool log` and fails on anything but Accepted; staples and validates a `.dmg`/`.pkg`/`.app` |
| `scripts/macos-sign-test.sh` | (nextest: `macos_sign_script`) | tests both offline: ad-hoc signing of real binaries, notarytool through a fake `xcrun` |

### One-time setup

1. **Developer ID Application certificate.** In Xcode → Settings → Accounts → your team → Manage
   Certificates → + → *Developer ID Application* (only the Account Holder can create one), or at
   developer.apple.com → Certificates → + → Developer ID Application, with a CSR from Keychain
   Access (Certificate Assistant → Request a Certificate from a Certificate Authority). It lands in
   your login keychain; `security find-identity -v -p codesigning` shows its name,
   `Developer ID Application: Your Name (TEAMID)`.
2. **Export the .p12.** Keychain Access → My Certificates → right-click the certificate (with its
   private key under it) → Export → `.p12`, with a strong password.
3. **App Store Connect API key** for notarization: appstoreconnect.apple.com → Users and Access →
   Integrations → App Store Connect API → Team Keys → + with the *Developer* role. Download
   `AuthKey_<KEYID>.p8` (only once); note the Key ID and the Issuer ID shown above the list.

### GitHub secrets

Repository → Settings → Secrets and variables → Actions → New repository secret:

| Secret | Value |
| --- | --- |
| `APPLE_CERTIFICATE_P12_BASE64` | `base64 -i developer-id.p12 \| pbcopy` |
| `APPLE_CERTIFICATE_PASSWORD` | the .p12's export password |
| `APPLE_API_KEY_P8` | the contents of `AuthKey_<KEYID>.p8` (or its base64) |
| `APPLE_API_KEY_ID` | the Key ID |
| `APPLE_API_ISSUER_ID` | the Issuer ID |
| `APPLE_SIGNING_IDENTITY` | optional: the identity name; default the certificate's `Developer ID Application: …` |

Or with the CLI: `gh secret set APPLE_CERTIFICATE_P12_BASE64 < <(base64 -i developer-id.p12)`,
`gh secret set APPLE_API_KEY_P8 < AuthKey_KEYID.p8`, `gh secret set APPLE_API_KEY_ID` (prompts).

The plugins and build jobs compile everything with no secret in reach (dependencies' build scripts
run there). The package job, which compiles nothing, imports the `.p12` into a temporary keychain
with a random password (plus Apple's Developer ID G2 intermediate), writes the API key to
`$RUNNER_TEMP` (mode 600), runs `scripts/release.sh package`, which stages, signs, notarizes and
packs, and deletes the keychain and the key in an `always()` step. Without the certificate secrets the artifacts are unsigned; without the
API key secrets they are signed but not notarized. Either way the job warns and the release is
always a draft.

### Locally

```sh
# the certificate in your login keychain; the API key file somewhere outside the repo
export APPLE_SIGNING_IDENTITY="Developer ID Application: Your Name (TEAMID)"
export APPLE_API_KEY_PATH=~/.private_keys/AuthKey_KEYID.p8 APPLE_API_KEY_ID=KEYID APPLE_API_ISSUER_ID=<issuer uuid>
just release                       # build, sign, .dmg, notarize, staple, pack

PDH_NOTARIZE=0 just release        # sign only
just sign                          # (re)sign the staged dist/pdh-*-macos-*/ (doesn't repack the tarballs)
APPLE_SIGNING_IDENTITY=- just sign dist/pdh-0.2.0-macos-arm64   # ad-hoc: try the hardened runtime, no account needed
just notarize dist/pdh-0.2.0-macos-universal.dmg
```

Instead of the API key, `APPLE_ID`, `APPLE_APP_PASSWORD` (an app-specific password from
account.apple.com) and `APPLE_TEAM_ID` work too; notarytool takes that password on its command
line, where other local users can see it in `ps`, so prefer the key. Never commit the `.p12`, the
`.p8` or a password; `dist/` holds no secrets.

### Verifying a signed release

```sh
codesign --verify --deep --strict --verbose=2 dist/pdh-0.2.0-macos-universal/bin/pdh
codesign -d --entitlements - dist/pdh-0.2.0-macos-universal/bin/pdh     # allow-unsigned-executable-memory
spctl -a -vv -t execute dist/pdh-0.2.0-macos-universal/bin/pdh           # source=Notarized Developer ID
spctl -a -vv -t open --context context:primary-signature dist/pdh-0.2.0-macos-universal.dmg
xcrun stapler validate dist/pdh-0.2.0-macos-universal.dmg               # The validate action worked!
codesign --verify --deep --strict /Applications/PDH.app                   # or dist/app-pdh-<ver>/PDH.app
spctl -a -vv -t open /Applications/PDH.app                              # source=Notarized Developer ID
```

## Automatic updates

Release builds update themselves from this repository's GitHub releases
(ADR 0046): the latest **published, non-draft, non-pre-release** release is
installed when its version is newer. So publish the draft the workflow makes
when it is ready, and keep the asset names (`pdh-<version>-macos-<universal|arch>[-no-web].tar.gz`
and `.dmg`) and each one's `.sha256` file: the daemon picks a
package by name and refuses one whose checksum or code signature does not
match. `pdh update --check` shows what a running PDH sees.

## Verifying a release

```sh
cd dist
shasum -c pdh-0.1.0-macos-arm64.tar.gz.sha256
shasum -c pdh-0.1.0-macos-universal.tar.gz.sha256
lipo -info pdh-0.1.0-macos-universal/bin/pdh        # x86_64 arm64

tmp=$(mktemp -d) && tar xzf pdh-0.1.0-macos-arm64.tar.gz -C "$tmp"
cd "$tmp/pdh-0.1.0-macos-arm64"
./bin/pdh --version                                 # pdh 0.1.0
./bin/pdh version                                   # pdh 0.1.0 (protocol 1)
./bin/pdh daemon status                             # starts the daemon from the unpacked directory
```

Run it from the unpacked directory: `profiles/` finds its plugins as `../plugins-dist/`, relative to
the profile file. The other way is an install: `bin/*` onto your `PATH` (the GUI and the TUI are
found next to `pdh`) and `profiles/`, `agents/`, `pipelines/`, `catalog/`, `skills/` and
`plugins-dist/` into `$PDH_HOME` (default `~/.pdh`), where later starts find them. `INSTALL.txt`
in the tarball says both.

## Publishing

CI publishes: `.github/workflows/release.yml`. Run it from GitHub (Actions → Release → Run
workflow, on `main`; or `gh workflow run release.yml -f draft=true`):

1. **prepare** (Linux): `python3 scripts/version.py apply` (what `just version` runs), commits
   `Release <version>` to `main`, tags `v<version>` and pushes both. It fails if that tag already
   exists, i.e. nothing bumped `workspace` since the last release. It pushes to `main` with the
   workflow's `GITHUB_TOKEN`, so a protected `main` must let GitHub Actions push.
2. **plugins** (Linux), **build** (two macOS arm64 runners at once: `build arm64` and the
   `build x86_64` cross build) and **package** (macOS): the phases above at the tag. Only
   `package` sees the Apple secrets, and it compiles nothing. Out come the arm64 and universal
   tarballs (and their no-web variants) with their `.sha256`; with the Apple secrets set, signed
   and notarized, plus a stapled `.dmg` of each (see "Signing and notarization").
3. **publish**: `gh release create v<version>` with the tarballs and `.dmg`s; the notes are the
   newest `CHANGELOG.md` section. A draft unless you untick `draft`; a build that isn't signed and
   notarized is always a draft.

Pushing a `v<version>` tag yourself (after `just version` and a commit) runs build and publish
for it, as a draft; the tag must match `Cargo.toml`. Tags the workflow pushes don't start it again.

`just release-publish` stays a local stub: it prints the `gh release create` command and exits 1.
`just release` itself tags, commits and pushes nothing.

What is still missing:

- Linux and Windows: `scripts/release.sh` has `release_linux`/`release_windows` stubs that exit 1.
  Linux would reuse the same steps with the GNU targets and `sha256sum`, once the data layout and
  the GUI question (pdh-vt falls back to vt100, gpui is macOS-only) are settled;
- caching between release runs: each one builds from scratch.

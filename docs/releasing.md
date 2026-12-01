# Releasing PDH

macOS only for now (Apple silicon and Intel, separately and as one universal build). Linux compiles
in CI but nothing packages it yet, and there is no Windows work.

```sh
just release                 # the version in Cargo.toml, host arch plus universal
just release 0.2.0           # the same build, named 0.2.0
PDH_RELEASE_UNIVERSAL=0 just release     # skip the universal build (no cross build)
```

`scripts/release.sh` is what the recipe runs; it does everything below in one
go and is safe to re-run (it cleans its own staging directories first).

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

4. Packs `dist/pdh-<version>-macos-<arch>.tar.gz` and writes its `shasum -a 256` next to it as
   `dist/pdh-<version>-macos-<arch>.tar.gz.sha256` (paths relative to `dist/`, so `shasum -c`
   works there).
5. Unless `PDH_RELEASE_UNIVERSAL=0`: adds the other architecture's Rust target if it is missing,
   cross-builds the same packages for it, and `lipo -create`s each native binary (`bin/*` and the
   three process plugins inside `plugins-dist/`) into `dist/pdh-<version>-macos-universal/`, packed
   the same way. The WASM plugins are architecture-independent and are copied unchanged.
   If the cross build fails, that is a warning, not an error: the host tarball stands and the log
   stays in `dist/.<triple>.log`.

The version comes from `[workspace.package] version` in the root `Cargo.toml`. An argument only
renames the artifacts; if it differs from `Cargo.toml` the script warns, because the binaries keep
reporting the `Cargo.toml` version. Branches never edit versions: each change to shipped code adds a
changeset in `.changes/` (`CLAUDE.md`, Rules → Versions; the format is in `.changes/README.md`), and
`just version` turns them into the version bumps before a release (see "Versions and changesets").

The arch name is `arm64` or `x86_64` (from `uname -m`).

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
2. **build** (macOS arm64 runner): `just release` at the tag: the arm64 and universal tarballs
   and their `.sha256`.
3. **publish**: `gh release create v<version>` with the tarballs; the notes are the newest
   `CHANGELOG.md` section. A draft unless you untick `draft`.

Pushing a `v<version>` tag yourself (after `just version` and a commit) runs build and publish
for it, as a draft; the tag must match `Cargo.toml`. Tags the workflow pushes don't start it again.

`just release-publish` stays a local stub: it prints the `gh release create` command and exits 1.
`just release` itself tags, commits and pushes nothing.

What is still missing:

- codesigning and notarization (`codesign --options runtime`, `notarytool submit`, `stapler`), so
  Gatekeeper does not quarantine the tarballs. Today macOS may do that; the note in `INSTALL.txt`
  says `xattr -dr com.apple.quarantine .`;
- a `.app` bundle for the GUI: there is no `Info.plist` or `package.metadata.bundle` yet, so
  `bin/pdh-gui` is a plain executable. Shipping an app means bundle metadata, an icon and
  `pdh gui` finding the bundle;
- Linux and Windows: `scripts/release.sh` has `release_linux`/`release_windows` stubs that exit 1.
  Linux would reuse the same steps with the GNU targets and `sha256sum`, once the data layout and
  the GUI question (pdh-vt falls back to vt100, gpui is macOS-only) are settled;
- caching between release runs: each one builds from scratch.

default: check

check:
    cargo check --workspace --all-targets

test:
    @just sweep
    sh scripts/wasi-sdk.sh
    cargo nextest run --workspace
    # --lib: unit tests only. Building the cdylib on Linux fails to link (rust-lld
    # rejects the `[async-lift]pdh:core/...` export names), and the doctests are
    # just wit-bindgen's generated export-macro examples.
    cd plugins && cargo test -q --lib --target "$(rustc -vV | sed -n 's/host: //p')" -p tool-fs -p tool-shell -p loop-react -p prompt-project-rules -p context -p tool-edit -p tool-search -p tool-diagnostics -p tool-git -p web-fetch -p web-fetch-jina -p web-fetch-firecrawl -p web-core -p web-search -p web-search-tavily -p web-search-exa -p web-search-firecrawl -p model-bedrock -p model-anthropic -p model-openai-compat -p commands-core -p compactor -p prompt-assembler -p skills -p hooks -p session-store -p router -p budget-ledger -p otel-exporter -p pdh-guest -p tool-ui -p trajectory -p memory -p plan -p todos -p codemax-guard -p code-mode -p ui-gallery
    @just sweep

# One-time setup: checks every tool (and installs what it can). Idempotent.
[doc("Check and install the tools developing PDH needs (macOS; idempotent)")]
init:
    bash scripts/init.sh

# Release tarballs in dist/ (macOS; see docs/releasing.md).
[doc("Build the macOS release tarballs into dist/ (`just release [version]`)")]
release version="":
    bash scripts/release.sh {{version}}

# The no-web variant is part of `just release` already; this makes it explicit.
[doc("Build the macOS release (the no-web variant included; PDH_RELEASE_NO_WEB=0 skips it)")]
release-no-web version="":
    PDH_RELEASE_NO_WEB=1 bash scripts/release.sh {{version}}

# Changesets (.changes/README.md): branches add them, a release applies them.
# The script's test is scripts/version-test.py (run by cargo nextest via crates/pdh-daemon/tests/version_script.rs).
[doc("Bump a version by hand: `just bump patch|minor|major [target]` (refreshes lock files)")]
bump level target="workspace":
    python3 scripts/version.py bump {{level}} {{target}}

[doc("List pending changesets, the level each target gets, and invalid ones")]
changes:
    python3 scripts/version.py status

[doc("Fail when shipped code changed since `base` without a changeset")]
changes-check base="main":
    python3 scripts/version.py check --base {{base}}

[doc("Apply the changesets: bump versions, refresh lock files, write CHANGELOG.md")]
version:
    python3 scripts/version.py apply

# Signing and notarization (docs/releasing.md); `just release` runs both when APPLE_SIGNING_IDENTITY is set.
[doc("Sign the release binaries with APPLE_SIGNING_IDENTITY (default: every dist/pdh-*-macos-*/; `-` = ad-hoc)")]
sign *paths:
    bash scripts/sign.sh {{paths}}

[doc("Notarize a signed .dmg, .zip, directory or binary with notarytool, stapling a .dmg")]
notarize path:
    bash scripts/notarize.sh {{path}}

# Documented stub: prints the `gh release create` it would run (CI should own this).
[doc("Show the `gh release create` command; publishes nothing")]
release-publish version="":
    bash scripts/release.sh --print-publish {{version}}

lint:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    sh scripts/wasi-sdk.sh
    cd plugins && cargo fmt --all --check && cargo clippy -q -- -D warnings

fmt:
    cargo fmt --all
    cd plugins && cargo fmt --all

# Cargo never deletes build units it no longer uses (tens of GB within days).
# Deletes units no build has read for 2 days (linked test binaries after 6 hours), then, while
# under 20 GB are free, the least recently used rest. Lists each profile once and prints a line
# per profile as it goes (`-u`: unbuffered); a second sweep while one runs skips. Runs at the
# start of `just test` (so also when tests keep failing) and before every self.check / self.eval
# (profiles/patches/selfhost.toml, cut off after sweep_timeout_s).
# The script's test is scripts/sweep-target-test.py (run by cargo nextest via crates/pdh-daemon/tests/sweep_target.rs).
[doc("Delete stale build artifacts in target/ and plugins/target (`just sweep true` previews)")]
sweep dry="false":
    @python3 -u scripts/sweep-target.py --min-free-gb 20 {{ if dry == "true" { "--dry-run" } else { "" } }} target plugins/target

# Kernel lines excluding tests (budget: 5,000)
loc:
    @cat crates/pdh-kernel/src/*.rs | wc -l

# Build all wasm plugins into ./plugins-dist/<name>/ (artifact, manifest, schema)
plugins:
    #!/usr/bin/env bash
    set -euo pipefail
    sh scripts/wasi-sdk.sh
    (cd plugins && cargo build --release -q)
    rm -rf plugins-dist && mkdir -p plugins-dist
    for manifest in plugins/*/pdh-plugin.toml; do
      dir=$(dirname "$manifest"); name=$(basename "$dir")
      artifact=$(sed -n 's/^artifact = "\(.*\)"/\1/p' "$manifest")
      mkdir -p "plugins-dist/$name"
      cp "$manifest" "plugins/target/wasm32-wasip2/release/$artifact" "plugins-dist/$name/"
      if [ -f "$dir/config.schema.json" ]; then cp "$dir/config.schema.json" "plugins-dist/$name/"; fi
      echo "plugins-dist/$name"
    done
    # Process plugins: native binaries next to their manifest.
    cargo build --release -q -p model-claude-sdk --bin model-claude-sdk
    cargo build --release -q -p mcp-bridge -p agent-cli
    for dir in proc-plugins/*/; do
      name=$(basename "$dir")
      mkdir -p "plugins-dist/$name"
      cp "$dir/pdh-plugin.toml" "target/release/$name" "plugins-dist/$name/"
      if [ -f "$dir/config.schema.json" ]; then cp "$dir/config.schema.json" "plugins-dist/$name/"; fi
      echo "plugins-dist/$name"
    done
    # Script process plugins: copied as they are.
    for dir in plugins-proc/*/; do
      name=$(basename "$dir")
      rm -rf "plugins-dist/$name" && cp -R "$dir" "plugins-dist/$name"
      echo "plugins-dist/$name"
    done

# Run the agent on the sample repo with the scripted model (no API key)
dev: plugins
    #!/usr/bin/env bash
    set -euo pipefail
    ws=$(mktemp -d) && cp -R fixtures/sample-repo/. "$ws"
    cargo run -q -p pdh-daemon -- run --profile profiles/test/mock.toml --workspace "$ws" --yes "Fix the failing test"

# ---- running PDH itself -----------------------------------------------------

pdh_home := env_var_or_default("PDH_HOME", env_var("HOME") + "/.pdh")

# Builds, tests and gates the commit in a throwaway worktree (always
# removed), then asks before handing over; sessions resume. Extra args go to
# `pdh upgrade`, e.g. `just upgrade HEAD --skip-tests`.
[doc("Upgrade the running daemon to a commit (default HEAD)")]
upgrade rev="HEAD" *args="":
    #!/usr/bin/env bash
    set -euo pipefail
    commit=$(git rev-parse --verify "{{rev}}^{commit}")
    short=${commit:0:12}
    if [ "{{rev}}" = "HEAD" ] && [ -n "$(git status --porcelain --untracked-files=no)" ]; then
      echo "note: uncommitted changes are not part of this upgrade (it builds $short)"
    fi
    cargo build -q -p pdh-daemon --bin pdh
    before=$(just _daemon-build)
    if [ "$before" = "$short" ]; then echo "the daemon already runs $short"; exit 0; fi
    wt="{{pdh_home}}/worktrees/upgrade-$short"
    git worktree remove --force "$wt" 2>/dev/null || true
    git worktree add -q --detach "$wt" "$commit"
    trap 'git worktree remove --force "$wt" >/dev/null 2>&1 || true; git worktree prune' EXIT
    ./target/debug/pdh upgrade --from "$wt" {{args}}
    echo "$(date -u +%FT%TZ) $before -> $short" >> "{{pdh_home}}/upgrades.log"
    echo "daemon now runs $short (was $before). Undo with: just rollback"

# Rebuilt, tested and gated like any upgrade; running it twice toggles back.
[doc("Hand the daemon back to the build before the last upgrade (or to a commit)")]
rollback rev="" *args="":
    #!/usr/bin/env bash
    set -euo pipefail
    target="{{rev}}"
    if [ -z "$target" ]; then
      log="{{pdh_home}}/upgrades.log"
      [ -s "$log" ] || { echo "no upgrades recorded in $log; pass a commit: just rollback <rev>"; exit 1; }
      target=$(tail -1 "$log" | awk '{print $2}')
      case "$target" in dev|none) echo "the build before the last upgrade ($target) can't be rebuilt; pass a commit"; exit 1;; esac
    fi
    echo "rolling back to $target"
    just upgrade "$target" {{args}}

# What the daemon runs, and the upgrade history.
daemon-status:
    #!/usr/bin/env bash
    set -euo pipefail
    [ -x ./target/debug/pdh ] || cargo build -q -p pdh-daemon --bin pdh
    ./target/debug/pdh daemon info | jq '{pid, binary, started, sessions, upgraded_from: .upgraded_from.pid}'
    echo "--- upgrades ({{pdh_home}}/upgrades.log)"
    tail -5 "{{pdh_home}}/upgrades.log" 2>/dev/null || echo "(none yet)"
    echo "--- gated builds ({{pdh_home}}/builds)"
    ls -t "{{pdh_home}}/builds" 2>/dev/null | head -8

# Stopping needs no new code, so the binary you have does it: a build first
# could queue for minutes behind another cargo holding this checkout's target/.
[doc("Stop the running daemon (waits for it to exit; the next client starts a new one)")]
daemon-stop:
    [ -x ./target/debug/pdh ] || cargo build -q -p pdh-daemon --bin pdh
    ./target/debug/pdh daemon stop

alias stop := daemon-stop

# No handover and no gate (that is `just upgrade`): the daemon stops, so open
# sessions end and resume on the next attach; the next client starts the new
# build. Takes what `just build` takes.
[doc("Stop the daemon, then `just build` (all, or one of: gui, tui, daemon, plugins)")]
restart what="all":
    #!/usr/bin/env bash
    set -euo pipefail
    [ -x ./target/debug/pdh ] || cargo build -q -p pdh-daemon --bin pdh
    # No daemon running is fine; any other failure to stop is not.
    if ! out=$(./target/debug/pdh daemon stop 2>&1); then
      case "$out" in *"no daemon is running"*) echo "no daemon running" ;; *) echo "$out" >&2; exit 1 ;; esac
    else
      [ -z "$out" ] || echo "$out"
    fi
    just build {{what}}

# `just build` builds everything: wasm and process plugins, the daemon, the GUI
# and the TUI. `just build gui|tui|daemon|plugins` builds one of them (gui and
# tui also build the `pdh` binary that launches them). `--bin` applies to every
# `-p`, so each binary is named.
[doc("Build all, or one of: gui, tui, daemon, plugins")]
build what="all":
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{what}}" in
      all) just plugins >/dev/null; cargo build -q -p pdh-daemon --bin pdh; cargo build -q -p pdh-gui -p pdh-tui --bin pdh-gui --bin pdh-tui ;;
      gui) cargo build -q -p pdh-daemon --bin pdh; cargo build -q -p pdh-gui --bin pdh-gui ;;
      tui) cargo build -q -p pdh-daemon --bin pdh; cargo build -q -p pdh-tui --bin pdh-tui ;;
      daemon) cargo build -p pdh-daemon --bin pdh ;;
      plugins) just plugins ;;
      *) echo "just build [all|gui|tui|daemon|plugins] (got '{{what}}')"; exit 1 ;;
    esac

[doc("Rebuild and start the native client (quit any open window first)")]
gui:
    cargo build -q -p pdh-daemon --bin pdh
    cargo build -q -p pdh-gui
    ./target/debug/pdh gui

[doc("Delete old gated builds, keeping the running one and the newest `keep`")]
clean-builds keep="3":
    #!/usr/bin/env bash
    set -euo pipefail
    current=$(just _daemon-build)
    ls -t "{{pdh_home}}/builds" | grep -vx "$current" | tail -n +$(({{keep}} + 1)) | while read -r b; do
      echo "removing build $b"; rm -rf "{{pdh_home}}/builds/$b"
    done

# The commit the running daemon was built from (12 chars), `dev` for a
# local build, `none` when no daemon is running.
_daemon-build:
    #!/usr/bin/env bash
    bin=$(./target/debug/pdh daemon info 2>/dev/null | jq -r '.binary // empty') || true
    case "$bin" in
      "") echo none ;;
      "{{pdh_home}}"/builds/*) basename "$(dirname "$bin")" ;;
      *) echo dev ;;
    esac

# Removes `pdh/sub-*` worktrees under $PDH_HOME/worktrees whose branch is
# merged into main and that have no uncommitted changes (with their build
# output), then deletes merged `pdh/sub-*` branches with `git branch -d`.
# Unmerged or dirty ones are listed, not touched. `just clean-worktrees true`
# only shows what it would do.
[doc("Remove merged subagent worktrees and branches (`just sweep true` previews)")]
clean-worktrees dry="false":
    #!/usr/bin/env bash
    set -euo pipefail
    root="{{pdh_home}}/worktrees"
    run() { if [ "{{dry}}" = "true" ]; then echo "  would: $*"; else "$@"; fi; }
    merged=$(git branch --merged main --format='%(refname:short)' --list 'pdh/sub-*')
    registered=""
    while read -r key value; do
      case "$key" in
        worktree) path="$value"; registered="$registered $path" ;;
        branch)
          branch="${value#refs/heads/}"
          case "$path" in "$root"/*) ;; *) continue ;; esac
          case "$branch" in pdh/sub-*) ;; *) continue ;; esac
          if ! grep -qx "$branch" <<<"$merged"; then
            echo "keep $path: $branch is not merged into main"; continue
          fi
          if [ -n "$(git -C "$path" status --porcelain 2>/dev/null)" ]; then
            echo "keep $path: uncommitted changes"; continue
          fi
          echo "remove $path ($branch, merged)"
          run git worktree remove --force "$path"
          # New layout: worktrees/<id>/<repo>, with worktrees/<id>/.cargo.
          parent=$(dirname "$path")
          if [ "$parent" != "$root" ]; then run rm -rf "$parent"; fi
          ;;
      esac
    done < <(git worktree list --porcelain)
    run git worktree prune
    for branch in $merged; do
      if ! git worktree list --porcelain | grep -qx "branch refs/heads/$branch"; then
        echo "delete branch $branch (merged)"
        run git branch -d "$branch"
      fi
    done
    # The old shared config's folder, once empty.
    if [ -d "$root/.cargo" ] && [ -z "$(ls -A "$root/.cargo")" ]; then run rmdir "$root/.cargo"; fi
    for dir in "$root"/*/; do
      dir=${dir%/}
      [ -d "$dir" ] || continue
      case " $registered " in *" $dir "*) continue ;; esac
      if ! git worktree list --porcelain | grep -q "^worktree $dir/"; then
        echo "note: $dir is not a git worktree (left alone)"
      fi
    done

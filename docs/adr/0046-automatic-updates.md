# 0046. Automatic updates from GitHub releases

- Status: accepted, 2026-12-13
- Builds on: 0013 (upgrade handoff), 0024 (Settings), 0043 (release builds
  without self-hosting)
- No kernel change. `PROTOCOL_VERSION` stays 1 (`daemon.update` is a new
  call; old clients never send it).

## Context

A source build of PDH improves itself through self-hosting (worktree →
self.check → self.eval → self.upgrade). A release build cannot: ADR 0043
compiles self-hosting out. People who installed PDH.app or a release
tarball had to notice a new release and reinstall by hand, restarting every
session.

## Decisions

1. **Where releases come from.** The daemon asks
   `https://api.github.com/repos/pdoronila/pdh/releases/latest`
   (`PDH_UPDATE_API` overrides the root). Drafts and pre-releases are never
   installed; a version is `MAJOR.MINOR.PATCH`, compared numerically.
2. **Which builds.** Only builds without self-hosting (`!SELFHOST_ENABLED`)
   update themselves, or any build with `PDH_UPDATE_FORCE` set (tests).
   A binary inside a source checkout refuses: it updates through
   self-hosting.
3. **When.** Two minutes after the daemon starts, then every six hours.
   `daemon.update {install}` (Settings → General's Check / Install buttons,
   `pdh update [--check]`) checks on demand; `install` installs even when
   automatic updates are off. One check or install at a time.
4. **What is installed.** The install kind is detected from the running
   binary: App (`PDH.app`, the `.dmg`), Tree (a release folder with `bin/`
   and `profiles/`), Loose (a lone binary; its tarball's `bin/`). The asset
   is picked by name (universal before this architecture, `-no-web` for a
   no-web build) with its `.sha256`.
5. **Verification.** The SHA-256 must match; on macOS the new binary (or
   the whole `.app`, deep) must be validly signed by the same team as the
   running one. A verified package is staged under
   `$PDH_HOME/updates/<version>` and reused.
6. **Applying.** Every replaced path is built beside its target
   (`.<name>.pdh-new`) and renamed in, the old one kept as
   `.<name>.pdh-old`, so any failure rolls everything back. Data folders
   (profiles, agents, pipelines, catalog, skills) merge: files a user added
   stay; `plugins-dist` is replaced whole. `$PDH_HOME`'s own copies of
   profiles, agents, pipelines and plugins-dist are refreshed the same way.
7. **Handing over.** With the same protocol, the daemon waits for idle
   sessions and hands over to the new binary exactly like a self-upgrade
   (ADR 0013), with the gate replaced by the checks above; a failed
   handover rolls the files back and resumes the sessions here. A release
   on another protocol is installed but not handed to: the state is
   `restart_needed` and clients ask for a restart.
8. **Switch and state.** Settings → General → "Automatic updates"
   (`auto_update`, unset = on). The state (`disabled`, `idle`, `checking`,
   `up_to_date`, `available`, `downloading`, `installing`, `installed`,
   `restart_needed`, `failed`) is in the Settings page and
   `$PDH_HOME/updates/status.json`; sessions log
   `daemon.update.available`, `daemon.update.installed` and
   `daemon.update.failed`.

## Consequences

- Releases must be published (not drafts) for anyone to get them, and
  keep the asset names and their `.sha256` files (docs/releasing.md).
- A protocol change still needs every client restarted.
- Installing into `/Applications` needs it writable by the user; when it is
  not, the update fails and says so, and nothing changes.
- Folder backups (`.<name>.pdh-old`) stay beside the install until the next
  update removes them.

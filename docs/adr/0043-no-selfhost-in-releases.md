# 0043. Release builds ship without self-hosting

- Status: accepted, 2026-12-11
- Builds on: 0009/0012/0013 (self-hosting, the eval gate, `pdh upgrade`),
  0011 (agents), the `no-web` build (docs/releasing.md)

## Context

PDH develops itself through the self-hosting loop: the built-in
`self-improve` agent brings the `selfhost` patch, whose native plugin gives
the `self.*` tools (`self.check`, `self.eval`, `self.merge`,
`self.upgrade`), and `pdh upgrade --from <worktree>` hands the daemon over to
a new build. All of it works on a checkout of PDH's own source.

A release (the tarballs and .dmg from `just release` and the Release
workflow) is a binary with its data folders and no source. It still shipped
the agent, the patch and the skill, so the agent picker offered an agent
that could only fail.

## Decisions

1. **A `no-selfhost` cargo feature on `pdh-daemon`**, off by default, so
   `cargo build`, `just dev`, `cargo nextest`, the eval suite, `pdh upgrade`
   and the self-hosting loop's own builds (`self.eval`) keep everything.
   It mirrors `no-web`: a negative feature, so a plain build is the full one
   and only the release opts out. `debug_assertions` was not used: release
   and dev release builds both use `--release`. The clients need no feature:
   they list agents from the daemon.
2. **What a `no-selfhost` build refuses** (`pdh_daemon::SELFHOST_ENABLED`
   false), each with one message saying self-hosting is not in this build:
   - the agent names `self-improve` and `selfhost` (`agent::locate`), and
     any agent with `kind = "self-improvement"`, by name or path
     (`agent::load`); `agent::listed` leaves them out, so no picker shows
     them;
   - the patch name `selfhost` (`settings::find_patch`);
   - the `selfhost` native: composition drops it from any profile or patch,
     a patch passed by path included, and its factory refuses to build;
   - `pdh upgrade`.
   The `selfhost` module stays compiled: the task list's eval-gated merges
   use its `judge`.
3. **Every release `pdh` is built with it.** `scripts/release.sh` builds
   `pdh-daemon` with `--features no-selfhost` (the no-web variant with
   `no-web,no-selfhost`) and leaves `agents/self-improve.toml`,
   `profiles/patches/selfhost.toml` and `skills/pdh-self-hosting` out of the
   staged tree. There is no release with self-hosting: improving PDH means a
   checkout of its source.
4. **CI** runs `pdh-daemon`'s tests with `--features no-selfhost`; tests that
   only make sense with self-hosting are compiled out there
   (`tests/self_hosting.rs`) or assert on `SELFHOST_ENABLED`.

## Consequences

- A release user sees `default`, `plugin-maker` and their own agents.
  `pdh run --agent self-improve` and `/patch selfhost` fail with the reason.
- A home copied from a dev install keeps its files, but a release daemon
  refuses them the same way.

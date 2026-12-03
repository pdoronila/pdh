# Changelog

## 2026-12-03

workspace 0.2.1

- GUI: the Archive and New workspace dialog modules are macOS-only like the rest of the GUI, so `pdh-gui` compiles on Linux again (CI). (workspace)

## 2026-12-02

workspace 0.2.0, pdh-codemax 0.1.1, pdh-review 0.1.1, plugins-workspace 0.1.1

- A fresh main session on demand: `session.main.new` (GUI ↻ on ◆ Main, TUI `/main new`, `pdh main new`) archives the current main session and starts a new one with a short deterministic handoff (delegated sessions, pending approvals, open tasks and todos, recent messages); results from the old one's delegations go to the new one. (workspace)
- Keeping the main session's context small: new main sessions start with codemax off (Settings' default is for the user's own sessions); `task.list {all: true}` lists other sessions' open tasks only, newest first, at most 30 compact rows (own titles cut at 120 chars); `sessions.read` cuts long turns unless `full: true`; `sessions.list` leaves out empty fields and the absolute workspace when it has a name, skips subagents unless `subagents: true`, and lists the newest 40 with a final note; `profiles/main.toml` trims old tool results to stubs at 40k tokens and after 2 turns. (workspace)
- License: PDH is MIT licensed (LICENSE at the repo root, shipped in the release tarballs; crate metadata and plugin scaffolds say `MIT`). (workspace, pdh-codemax, pdh-review, plugins-workspace)
- self.check ignores changesets (`.changes/`): they no longer force a whole-workspace test run, and a commit that only adds changesets runs no tests. (workspace)
- Workspaces: a session's relative folder is made absolute and clean at create so it matches its workspace; the GUI no longer retries a failed workspace.list every poll or clones the session list each tick. (workspace)

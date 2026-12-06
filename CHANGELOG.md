# Changelog

## 2026-12-06

workspace 0.3.0, model-anthropic 0.2.0, model-mock 0.1.1, plan 0.2.0, todos 0.1.1

- Global host follow-ups: a pipeline run from the Pipelines form that fails to start deletes the empty "Pipeline: <name>" session it made (new plugin-only `sessions@1` `delete`, for unused sessions only), and a failed `session.global` lookup shows on the Tasks page with Retry instead of "Loading tasks…" forever. (workspace)
- Automations page: run agents on a cron schedule or when a todo is proposed, with per-automation agent (auto rules by workspace), codemax, code mode and mode; Settings → General can let automations approve their own self.merge/task.merge once the gates pass. (workspace)
- Codemax: the plan prompt tells the plan model a smaller model implements the approved plan, so it writes a self-contained hand-off, and the approval tells the implement model to work from the plan instead of re-exploring. (workspace, plan)
- Codemax review turns run only in top-level sessions; agent.run subagents no longer queue their own review. (workspace)
- Instant startup: the sidebar and last chat draw from a local cache, sessions are read before they resume, and the daemon persists session-list metadata and loads plugins in parallel. (workspace)
- In-process `pdh run` sessions are labelled with the owner tag of their home (their folder names the session id), so they are swept after a crash; the leftover sweep no longer holds the log lock across a container destroy (the lock is probed on a blocking thread first, then released, and retaken best effort to record the event). (workspace)
- Leftover sweep warnings print the backend's error text instead of `Some("…")`, and a failed probe or recording task is reported as such rather than as an unreadable log. (workspace)
- Factory: a repo's `.pdh/project.toml` takes `[checks] eval` (run after lint) and `[[deploy]]` steps that run in the main checkout in the background after a task merge or `self.merge` touched their `paths` (events `project.deploy.started`/`.finished`, the task's note); PDH's own file rebuilds the plugins, and only announces the daemon upgrade (the daemon step has no `run`; the running daemon is not replaced). (workspace)
- `self.upgrade` works after `self.merge` (the task list may already have removed the worktree: the merged commit is used); a task's branch that can't be deleted no longer fails its cleanup. (workspace)
- self.upgrade falls back to the merged commit only when the worktree is gone; Discard notes a branch it could not delete. (workspace)
- Settings → Providers & keys: a local Anthropic-Messages server and custom providers (name, base URL, bearer key, models), a web search & fetch switch with its keys, OpenRouter and AWS Bedrock cards removed; `model-anthropic` gets `auth = "bearer"` and takes a base URL with or without `/v1`; a `no-web` build (cargo feature, release tarballs `-no-web`) without web search and fetch. (workspace, model-anthropic)
- A cancelled `task.merge` or `task.check` no longer leaves the task stuck in Merging. (workspace)
- The Tasks page says "Connecting to the daemon's task list…" until the global host is attached, then "Loading tasks…"; the todos plugin dedupes its view per session. (workspace, todos)
- Todo cards on the Tasks page get a Codemax button: it starts the todo's session with codemax on. (workspace, model-mock)
- TUI: a held message whose submit failed on a lost connection may have reached the daemon, so it is never sent again: it goes back to the composer (current session) or is named as possibly delivered (other sessions); the messages after it, never sent, stay held in order (ahead of ones typed later), a message the daemon refused stays held, and messages re-held by a late result after a reconnect go out at once when their session is already attached. (workspace)
- The TUI draws only the newest 80 steps of a session, with a 'show earlier' row (like the GUI), so long sessions open and stream fast. (workspace)
- TUI: messages held while a session opens are sent in order by one task, and messages typed while that batch runs wait behind it; a batch that fails partway keeps the unsent messages held and says how many; after a reconnect, held messages that will not go out are returned to the composer (current session) or named in the status; a session whose attach fails backs off (5 s doubling to 60 s) instead of reopening every tick, and a reconnect clears that backoff. (workspace)
- TUI: a session is read (log.read, compact) before it attaches, so it draws before its resume ends; messages sent while it opens wait and go out once it is attached; the session you look at attaches before the others. (workspace)
- TUI: when the selected row's whole turn scrolls out of the window, the cursor lands on the "earlier steps" row; streamed events no longer build the row list twice; Transcript::would_apply helper. (workspace)
- A self-upgrade to a build that exits at once reports that it exited before it was ready, not a broken pipe. (workspace)
- Tasks page and Plan tab: buttons in one row with primary/danger/quiet styles, cards with edges, compact cards; the plan's buttons stay visible while it scrolls. (workspace, plan)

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

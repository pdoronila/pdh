# 0038: Global views live in the daemon, not in sessions

Status: accepted (2026-11-30). Amends ADR 0022 (task list), 0027 (pipelines) and 0037 (the Tasks page). Builds on ADR 0023 (the main session's `role` file) and 0036 (archive).

## Context
The task list (`pdh.tasks`) and the pipelines (`pdh.pipeline`) are `ui.view.updated` views in region `global`. Every session mounted its own instance, and clients only get views through an attached session, kept in that session's transcript. So the GUI's Tasks page said "Open a session to see tasks" with no session open, the sidebar's "☑ Tasks n" had no count, and the Pipelines tab was missing — though both lists are global (`$PDH_HOME/tasks`, `$PDH_HOME/pipeline-runs`). Each session also redrew the same list, and a button went to whichever session happened to be open.

## Decision
1. **A global host.** The daemon keeps one hidden, daemon-owned session per `$PDH_HOME`, found by its `role` file `global` (like the main session's `main`), with workspace `$PDH_HOME/global` and title "Global".
   - **Its profile** is written by the daemon (`pdh_daemon::global::profile`), not composed from a profile file, layers or Settings: `tasks` and `pipeline` in their global mode (`config = { global = true, home = $PDH_HOME }`), `sessions` (the factory's reviewer, pipeline stages, Retry and Cancel in other sessions), and a native `global-host` in the `loop` slot. The session driver needs an `agent-loop@1`; this one never calls a model and refuses `run_turn`. No model, policy, prompt or WASM plugin is mounted.
   - **The task list's gate follows Settings:** `factory = true` when the `factory` patch is switched on in Settings (off under `--safe`). Switching the patch rewrites the running host's profile, which reloads the slot.
   - **Lifecycle:** created on the first `session.global` (one at a time, like `session.main`), resumed with this build's profile when the daemon starts (if the home has one) or on the next call. A restart or an upgrade handoff resumes it like any session.
   - **Hidden and protected:** not in `session.list` or `session.search` (so not in the sidebar, the Agents list or `sessions.list`), never archived (by hand or by `archive_after_days`), and `turn.submit`, `session.mode_submit`, `session.configure`, `session.close`, `session.delete`, `session.fork` and `session.archive` refuse it. Header-mode and codemax broadcasts skip it.
2. **Protocol.** `session.global {}` → `{session_id, created}`. Clients attach to it with the normal `session.attach` and send its buttons with `ui.command` to its id. `PROTOCOL_VERSION` stays 1; an older daemon answers "unknown method" and the GUI keeps waiting.
3. **Buttons act on the task's or run's own records.** The global host has no repo and no composer:
   - **Import:** `pdh/sub-*` worktrees under `$PDH_HOME/worktrees` are imported for every repo they belong to (`tasks::import_all`), not just the session's.
   - **Start / Plan** a todo: a new session in the todo's repo; a todo whose repo is gone says so instead of starting in `$PDH_HOME/global`. The new session has no `delegated_by` (it is yours, not the host's).
   - **Ask agent to rebase:** the request goes to the session that made the task (queued if it is busy) and the client opens it; if that session can't take it (gone, archived, or the task was imported by the host), a new session starts in the task's repo with the request.
   - **Merge, Check, Discard, todo Edit/Deny/Delete/Done** already acted on the task's recorded repo, base, branch and worktree. Their events (`task.changed`, `task.merged`, `task.triaged`, …) are logged in the session that made the change: for a button on the Tasks page, the global host.
   - **Pipelines:** the host's view lists every session's runs (up to 10, "Runs"), and their Retry and Cancel go to the session hosting the run through `sessions@1`. The Run form has no default repo (it asks for one). A run started there is not hosted by the global host, which has no approval bar (`tool-registry@1`): the host checks the repo and the pipeline, starts a new, ordinary session in the repo through `sessions@1.start` (`idle: true`, no first turn; profile `coding` with the `factory` patch; title "Pipeline: <name>"; top-level, not delegated), and hands it the form's `run` with `sessions@1.command`. That session hosts the run as if its own form had started it: its `gate` stages ask in its approval bar, its stage sessions nest under it, and the host's view lists the run under "Runs" with "Open the session running it". The form's answer names the run and the session (`{note, run, session}`).
   - **Per-session instances are unchanged:** their tools (`task.*`, `pipeline.*`, `/pipeline`), events and views stay, so tool specs, the TUI and the eval goldens don't change.
4. **Clients.** The GUI calls `session.global` after every connect and attaches the host (`compact: true`) for the life of the connection, from where its transcript left off (a new id starts it over). Its events go to a transcript of their own (`Root.global`), never `transcripts`, the sidebar or `current`.
   - The Tasks page, the sidebar's "☑ Tasks n", and the side panel's global tabs (Pipelines) read `global`-region views only from the host. `global` views arriving from ordinary sessions are ignored: one source of truth.
   - A button of one of the host's views sends `ui.command` with the host's id; `open-session` answers work with no session open.
   - Until the host's view arrives the page says "Loading tasks…".
   - The TUI has no global views of its own (its Panels tab shows the open session's views), so it is unchanged.

## Consequences
- Tasks and pipelines are visible and actionable with no session open, and one instance draws them instead of one per open session.
- One more session folder per home (`sessions/<id>` with `role` = `global`), with a small log: its views, task and pipeline events.
- Two ways to act on a task: the page (through the host) and an agent's tools (in its session). Both write the same store, so each sees the other's change on the next redraw.
- A pipeline started from the Pipelines tab gets a session of its own ("Pipeline: <name>") in the sidebar: that is where its gates are approved, as for a run started from a session.
- No kernel change and no WIT change.

## Code
- `crates/pdh-protocol`: `SessionGlobal`, `GlobalSession`.
- `crates/pdh-daemon/src/global.rs`: the profile, `NoTurns` (`global-host` in `natives.rs`).
- `crates/pdh-daemon/src/server/global.rs`: `Sessions::global`, `find_global`, `is_global`, `refuse_global`, `refresh_global`; `server/mod.rs` resumes it at start; `sessions.rs` `list`/`search_where` skip it; `archive.rs`, `conn.rs`, `settings_page.rs` refuse or skip it.
- `crates/pdh-daemon/src/tasks.rs`: `TasksPlugin::global`, `import_all`, `Shared::rebase_elsewhere`, `start_todo` in the todo's repo.
- `crates/pdh-daemon/src/pipeline/mod.rs`: `Engine.global`, `repo_dir`, `Ui::elsewhere` (Retry and Cancel in the hosting session), `Ui::host_run` (the form's run in a new session); `orchestrator.rs` `Start.patches`, `sessions@1.start {idle, patches}`.
- `clients/gui`: `bridge.rs` `Cmd::FindGlobal`, `Cmd::AttachGlobal`, `Update::Global`; `tasks_page.rs` `GlobalHost`, `global_found`; `panels.rs` `region_views` (global from the host), `view_transcript`; `window.rs` `run_action`, `on_event`, `receive`; `commands.rs` `open-session` without a session.
- Tests: `crates/pdh-daemon/tests/tasks.rs` `the_global_host_shows_and_merges_tasks_without_a_session`; `crates/pdh-daemon/tests/pipeline.rs` `a_run_from_the_global_form_is_hosted_by_a_new_session_whose_gate_asks`; `clients/gui/src/window.rs` `the_tasks_page_works_without_a_session_from_the_global_host`; `global::tests`.

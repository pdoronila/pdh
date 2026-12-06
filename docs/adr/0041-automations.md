# 0041. Automations: scheduled and todo-driven agents

- Status: accepted, 2026-12-05
- Builds on: 0032 (todos), 0038 (the global host), 0027 (pipelines),
  0025 (codemax), 0030 (code mode), 0024 (Settings)
- Amends: 0009/0012's "self.merge needs a human", for automation sessions
  while the Setting below is on

## Context

Agents file todos (`task.propose`, ADR 0032) on the Tasks page, but a person
still reads each one and clicks Start. Recurring work (a nightly sweep, a
weekly dependency check) has no home either: someone has to remember to
start it. We want both to run on their own, with the same gates a person's
work goes through, and with the person deciding how far they go.

## Decisions

1. **A global-host plugin.** `pdh.automations` (crates/pdh-daemon/src/
   automations) is a native plugin mounted only in the daemon's hidden
   global host (ADR 0038), beside `tasks` and `pipeline`. It publishes a
   `global`-region view, which the GUI draws as a centre page (sidebar
   "⏱ Automations", between Archive and Tasks). Automations are stored as
   `$PDH_HOME/automations/<id>.json`. Sessions start through
   `Orchestrator::start`, the path the todo Start button uses. Each firing
   is logged as `automation.fired {automation, target, session, note}`.
2. **Triggers.** *Schedule:* a 5-field cron expression (plus `@hourly`,
   `@daily`, `@weekly`, `@monthly`), in local time; the first tick only
   schedules, and missed runs fire once. *On new todo:* a todo proposed
   after the automation was last switched on (`enabled_at`), optionally
   filtered by category and a repo-path substring. Each todo is handled
   once; its todo is marked accepted with the session as `child_session`.
   The plugin looks again on a file change (tasks, automations,
   settings.toml) or every 30 s.
3. **Actions.** A plain session (the todo, then the automation's prompt,
   by default "work it through to the end and merge it"), or
   `pipeline:<name>`: an idle session with the factory patch runs the
   pipeline, as `pipeline.run` with a repo does.
4. **Per-automation settings.** Codemax, code mode, mode (auto, ask,
   plan), the Auto-merge chip, `max_per_day` (default 3) and the agent:
   a name, `default`, or `auto` — the first rule `path contains=agent`
   matching the workspace, then `<repo>/.pdh/automation.toml`'s
   `agent = "…"` (not `.pdh/project.toml`, which denies unknown fields),
   then the default. At most one live session per automation.
5. **Auto-merge is a Setting.** Settings → General → Automations →
   "Auto-approve merges in automations" (`settings.toml`
   `automation_auto_merge`, default off), plus each automation's
   Auto-merge chip. When the chip is on, the daemon writes
   `sessions/<id>/auto_merge` (the automation id) as it starts the
   session, and a watcher in that session answers its
   `tool.call.approval.requested` for `self.merge` and `task.merge` only,
   reading the Setting at each approval, so switching it off stops
   auto-approval at once. It logs `automation.auto_approved {call_id,
   name, automation}` before it answers. The gates stay: `self.merge`
   still needs a passing `self.eval` for that commit and no blocking
   review; `task.merge` still runs the repo's checks, eval gate and
   review. `self.upgrade`, `plugin_promote`, `git.push`, budget
   extensions and calls from inside `code.run` scripts still ask.
   Subagents (`agent.run` children) are other sessions without the file:
   they never get the grant.

## As built

- `automations/cron.rs` (parser, `next_after`), `store.rs` (types, store,
  agent choice), `engine.rs` (scan, tick, run now; tested with a fake
  orchestrator), `mod.rs` (plugin, view, commands).
- `orchestrator::Start` gained `code_mode` and `auto_merge`;
  `server/sessions.rs` holds the grant file and its watcher, re-armed when
  a session resumes.
- GUI: `clients/gui/src/automations_page.rs`; Settings → General card.
- With codemax on and mode auto, the session skips codemax's plan-approval
  wait; choose mode `plan` to keep it (plan approval is never
  auto-answered).

- The background loop and Run now fire under one lock, so a todo or a due
  schedule is recorded before the other path looks; a schedule due while
  its last session still runs records a skipped run.
- Page edits take the same lock, so a launch in flight cannot write back
  an automation that was switched off, edited or deleted meanwhile.
- The watcher answers guarded merge approvals on purpose (the grant is
  the human's standing yes); external asks (`external: true`) still ask.
  A merge approval left pending across a daemon restart is not re-sent,
  so it waits for a person.
- A `pipeline:<name>` action's grant file is on the session hosting the
  run; its stage sessions do not get it, so their merges still ask.

## Open questions

- Passing the grant to a pipeline's merge stage.

- Tools for the main session to list and change automations.
- Webhook and CI triggers (ROADMAP workstream 2).
- Catching up on every missed cron run instead of one.

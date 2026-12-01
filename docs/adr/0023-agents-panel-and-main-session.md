# 0023: The Agents panel and the main session

Status: accepted (2026-11-22).

## Context
The sidebar was one flat list of sessions, but work now runs where you never opened anything: `agent.run` subagents, external agent CLIs (`claude_code.task`), several agents under one session. There was no single place to see what is working right now and on what. And every piece of work had to be started by hand, in the right folder.

## Decisions
1. **Sessions say what they are doing.** `session.list`'s `SessionInfo` gains (additively):
   - `doing`: `thinking`, the running tool (an external agent's own calls show as "claude code: Edit"), `waiting for you: <tool>`, "agent.run (2 subagent(s))"; `None` between turns;
   - `ended` and `outcome` (`finished | failed | cancelled`) of the last turn;
   - `role` (`main`) and `delegated_by` (who started it).

   The daemon folds `doing` from events every log already has. This happens in the incremental session summary (`read_meta`, which reads only appended lines). `role` and `delegated_by` are one-line files in the session folder, like `title`.
2. **The Agents list** (`pdh_client::agents`, shared by the GUI and TUI):
   - **Rows:** every session running or waiting on you, plus those whose last turn finished or failed in the last 10 minutes, with what started them ("from <parent>", "from Main"), `doing`, and how long.
   - **Order:** waiting first, then working, then recently finished.
   - **GUI sidebar:** ◆ **Main** on top, then two sections that fold: **Sessions** (the old list, without Main) and **Agents**. The fold state is saved in `gui.json`.
   - **TUI:** an Agents box under Sessions, and `/main`.
3. **The main session** (`session.main`):
   - **One per daemon home,** created on first call. Its workspace is `$PDH_HOME/main` (empty: it isn't a project), its profile is the client's or the one named `main`, and its `role` file says `main`.
   - **Profile `profiles/main.toml`:** extends `coding`, runs on Opus 5.5 (then Sonnet 5.5), and has a persona: split the work, hand each piece to a session in the right repo, follow up.
   - **Its policy:** denies edits, `fs.write`, shell and `agent.run` (work happens in sessions, which you can follow), and allows `sessions.*`, reading, web and memory.
4. **The native plugin `orchestrator`** gives the main session `sessions.list`, `sessions.start`, `sessions.send` and `sessions.read`. Starting and sending need no approval: you drive the main session. Delegated sessions keep their own policy.
   - **How it reaches the daemon:** through a new `Orchestrator` trait (`Links.orchestrator`, like the upgrader), so the plugin never sees `Sessions`.
   - **`sessions.start`:** creates a top-level session (`delegated_by` = main) and submits the task.
   - **`sessions.send`:** resumes a session if needed and queues the text (or steers it, ADR 0021).
   - **Logging:** each delegation logs `orchestrator.delegated`.
5. **Results come back on their own.** The daemon watches each session the main session handed work to.
   - **Each turn it ends** becomes a queued turn in the main session: `↩ [Session "<title>" (<id>) finished turn <n>]` and its last answer (≤1500 chars), or `failed: <error>`. So the main session reacts by itself.
   - **In the GUI,** these show as "↩ from a session", not as your message.
   - **Loop guard:** after 20 such reactions in a row without a message from you, results arrive as notes and wait for you. The router's budgets still apply.

## Starting a fresh main session (2026-12-01)
A main session lives for months, and its context fills with work long finished. `session.main.new` (`SessionMainNew {profile?}` → `MainRotated {session_id, previous?, handoff}`) starts over without losing the thread:
- **Who may.** Serialized with `session.main` (one lock). With no main session it creates one like `session.main` (`previous` none, empty handoff). A main session with a turn running or an approval waiting is refused with `BUSY`; nothing changes.
- **The new one** is made like the first: workspace `$PDH_HOME/main`, title "Main", role `main`, default settings (no codemax or code mode carried over). Its profile is the request's, else the old one's `settings.source` if that file still exists, else the profile named `main`.
- **The old one is retired:** its `role` file says `main-previous`, a `next_main` file in it names the new id and a `previous_main` file in the new one names the old id, and it is archived (`by: user`; ADR 0036). If archiving fails the rotation still succeeds: it is no longer main either way. Workspace seeding skips `main-previous` like `main`, and the Agents list labels its delegations "from Main".
- **The handoff is deterministic,** built by a pure function (`server::main_rotate::handoff_digest`) from: the sessions the old one delegated to (not archived, newest first, at most 12, those waiting for you first), the open tasks and todos it added (at most 10 each), the last 5 messages you wrote (handbacks and plan approvals skipped, 200 chars each) and its last answer (600 chars). Each section and the whole (3,000 chars) are capped, and empty sections are left out. It starts "Handoff from the previous main session (<id>):" and ends "Its full log stays readable in the Archive." Only the log's `session.user`/`session.assistant` events are hydrated (ADR 0036's filtered scan).
- **Not a model summary:** a digest is free, instant and predictable, and the old log is still there in the Archive (open it read-only, or restore it) when more is needed.
- **The handoff reaches the model as a `session.note` {source: `handoff`}** in the new session, which the session store folds into its messages: the first turn sees it, and no turn is submitted.
- **Results keep flowing.** A watched session's turn ends go to the current main session (`find_main`), falling back to the one that started the watch, so the old one's delegations report to the new one.
- **Clients:** the GUI's ↻ on ◆ Main asks "Start a fresh Main? The current one moves to the Archive with a short handoff." (Start fresh / Cancel); the TUI's `/main new` (typing it is the confirmation); `pdh main new [--yes]` asks on a terminal and refuses without `--yes` otherwise, then prints the new id, the previous one and the handoff.

## Keeping the main session small (2026-12-01)
Measured on a real main session: its context grew from 16.8k to 69.5k input tokens over 24 user turns, and compaction never ran (trim_at 100k, compaction limit 512k). One `task.list {all: true}` returned 31.6 KB (+15.6k tokens, 23% of the final context), `sessions.read` up to 10 KB, `sessions.list {active_only: true}` 4-6 KB; codemax was on for main, adding plan.submit and "The plan is approved" copies (~18 KB) and Opus/Sonnet model swaps that restart `claude -p` (cache misses). Three fixes: new main sessions are created with `codemax: Some(false)` whatever Settings' default says (the header chip still turns it on); the orchestration tools return less — `task.list {all: true}` lists only other sessions' open tasks (pending, done-unmerged or merging; todos have their own listing), newest first, at most 30, as compact rows, while the caller's own rows keep everything but a title cut at 120 chars, and a note counts what was left out — `sessions.read` cuts each turn's `asked` at 600 and `answered` at 2,500 chars with a marker (`full: true` for all of it), and `sessions.list` leaves out absent fields and the absolute `workspace` when the row names its `workspace_name`, skips subagents unless `subagents: true`, and lists the newest 40 (still a plain array, with a final `{note}` element only when some were left out); and `profiles/main.toml` sets the compactor's `trim_at = 40000` and `trim_after_turns = 2`, so old tool results go to stubs earlier (coding keeps the 100k/3 default).

## Consequences
- **No kernel or WIT change.** The protocol gains `session.main` and optional `SessionInfo` fields (`PROTOCOL_VERSION` stays 1).
- **The main session recomposes its profile on resume.** It lives for months, so `session.resume` rebuilds its `profile.toml` from its `settings.json` before starting it, instead of the one composed when it was made. The rebuild reads `settings.source`, the absolute path of the `main` profile saved when the session was created, so edits to that file and the plugins it loads now are picked up, but a `main` profile added elsewhere later (another directory earlier in the lookup) is not. If the rebuilt profile doesn't start, the stored one is put back and started. Any other session whose stored profile fails to load a plugin (a capability or config its manifest no longer grants, a plugin whose files moved: `LoadError` `Capability`, `Io`, `Manifest`, `Config`, `Schema`) is recomposed from its settings once and retried; if that fails too, its stored profile is restored and the first error returned.
- **A watch lasts while the daemon runs.** After a restart, sessions delegated earlier no longer report back until the main session sends them work again.
- **Not done:**
  - a cost and budget view per delegation;
  - the main session choosing a profile or agent by itself beyond what `sessions.start` takes;
  - external agents as their own rows (they show as their session's `doing`).

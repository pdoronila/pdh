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

## Consequences
- **No kernel or WIT change.** The protocol gains `session.main` and optional `SessionInfo` fields (`PROTOCOL_VERSION` stays 1).
- **The main session recomposes its profile on resume.** It lives for months, so `session.resume` rebuilds its `profile.toml` from its `settings.json` before starting it, instead of the one composed when it was made. The rebuild reads `settings.source`, the absolute path of the `main` profile saved when the session was created, so edits to that file and the plugins it loads now are picked up, but a `main` profile added elsewhere later (another directory earlier in the lookup) is not. If the rebuilt profile doesn't start, the stored one is put back and started. Any other session whose stored profile fails to load a plugin (a capability or config its manifest no longer grants, a plugin whose files moved: `LoadError` `Capability`, `Io`, `Manifest`, `Config`, `Schema`) is recomposed from its settings once and retried; if that fails too, its stored profile is restored and the first error returned.
- **A watch lasts while the daemon runs.** After a restart, sessions delegated earlier no longer report back until the main session sends them work again.
- **Not done:**
  - a cost and budget view per delegation;
  - the main session choosing a profile or agent by itself beyond what `sessions.start` takes;
  - external agents as their own rows (they show as their session's `doing`).

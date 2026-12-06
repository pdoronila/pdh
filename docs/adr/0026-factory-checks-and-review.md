# 0026: The software factory's first gate: per-repo checks, a reviewer, and sessions@1

Status: accepted (2026-11-23). Phase 1 of `ROADMAP.md`.

## Context
- **The merge gate was PDH's own.** A repo was "gated" if it had `evals/baseline.json`, and the gate built PDH and ran its eval suite. Other repos merged with no checks, and gate output went nowhere.
- **Results only came back as turns.** The main session's orchestrator could start sessions, but answers came back only as new turns in the caller, so no plugin could start a session and wait for its answer.
- **What the roadmap needs:** per-repo verification and an independent reviewer, as a switch you can leave off.

## Decisions
1. **A switch: the `factory` patch** (`profiles/patches/factory.toml`).
   - **What it adds:** it sets the tasks slot's `config.factory = true` and adds the `sessions` slot.
   - **Turning it on:** in Settings → Plugins (patches every new session starts with), or `/patch factory` in a session.
   - **Off,** tasks behave as before.
   - **On,** a repo without `.pdh/project.toml` behaves as before too.
2. **`.pdh/project.toml`** (`project.rs`):
   - **`[checks]`:** `build`, `test`, `lint` (argv lists, run in that order) and `timeout_s` (default 1800 s per command).
   - **`[review]`:** `agent`, `profile`, and `block_on` (`block` by default, or `changes`).
   - **Trust:** it is read from the main checkout (`task.repo`), never the task's worktree, so a branch can't loosen its own gate. This is the same rule as `evals/gate.toml`.
3. **The gate order on Merge** (`tasks.rs`, `Shared::gates`):
   1. the checks, in the task's worktree, on the host for now (phase 3 moves them into a container);
   2. the eval gate, when the repo has one;
   3. the review.

   Each step sets the task to Merging with a progress note ("checks: test…", "review: …"). A failure puts it back to Done with the reason, and nothing merges. **Check** (a button, and the `task.check` tool) runs the same steps without merging.
   - **Results:** `task.checks {id, commit, passed, results, log}` and `task.review {id, commit, verdict, findings, session}` are logged. The task keeps `checks` and `review` for its card.
   - **Output:** the checks' output goes to `$PDH_HOME/tasks/<id>.checks.log`.
   - **A passing Check is reused.** It records `passed {commit, project}`: the branch's commit and the hash of `.pdh/project.toml`. The card then offers **Merge** (and **Check again**). A merge of that same commit under that same file skips the checks and review, and runs only the eval gate, which Check doesn't run. Any new commit or edit to the project file runs everything again.
   - **The card:** each check and the review's verdict show as colored badges, using a new `badges` view-tree node (additive; ok/warn/error tones). Each finding is a row tagged with its severity that expands to its text. The Tasks panel is resizable from its left edge, and its width is kept in `gui.json`.
4. **The reviewer** (`agents/factory/reviewer.toml`). It's in a subfolder, so the agent picker (default, self-improve) doesn't list it. `agent::locate` looks in `factory/` after the plain folders.
   - **Tools:** read-only (`fs.read/list/search`, `search.*`, `git.diff/log/status`), allowed up front because it runs unattended.
   - **Its task:** the task's title and summary, plus `git diff base...branch` capped at 60k characters and marked as data. Its workspace is the task's worktree. The builder's reasoning is not included.
   - **Its answer:** it ends with a fenced JSON block, `{verdict: approve|changes|block, findings: [{file, line, severity, text}]}`. The last such block counts. No verdict counts as `changes`, noted as "the reviewer gave no verdict".
   - **Its session:** it's an ordinary session (titled "Review: <task>", delegated by the task's session), so you can open it from the card (**Open review**).
5. **`sessions@1`** (native `sessions` plugin, `orchestrator.rs`): the orchestrator's tools as a service, for plugins.
   - **Methods:** `list`, `start` (with `notify: false`, the answer is not pushed back as a turn), `send`, `read`, and **`wait {id, timeout_s, turn?, paused?}`**.
   - **`wait`** answers `{status: finished|failed|incomplete|paused|timeout|idle, text, error?}`.
   - **No missed answers:** for a session started with `notify: false`, `wait` listens from before its task goes in.
   - **Unattended children:** a session started with `notify: false, child: true` (pipeline stages, reviews) gets `unattended` in its settings and a loop `continue_timeout_s = 300` (unless its profile or agent sets one; the reviewer agent does). A continue ask nobody answers then times out (`{approved: false, timed_out: true}` from the registry) and the turn ends incomplete with `paused: true` instead of waiting forever (added 2026-11-29).
   - **A pause is not a failure** (added 2026-11-29, `server/later.rs`). When a turn ends paused, the daemon logs a `later` question in that session: `tool.call.approval.requested {call_id: "loop-continue-<seq>-later", name: "loop.continue", input: {steps, additional_steps}, reason: "Paused at N steps while you were away. Continue this task for up to M more steps?", guarded: true, external: true, later: true}`, caused by the `session.turn.incomplete`. It is an ordinary pending approval: it shows in the approval bar (a child's under its parent) and notifies, `--yes` does not answer it (guarded), and it is rebuilt into the session's pending approvals when the session is loaded again (a daemon restart). A new turn dismisses it (`superseded: true`).
     - **Yes** submits "Continue the task from where you stopped; you have M more steps." into the same session (queued, the way `send` does), so its history carries on; if that submit fails, a `session.turn.incomplete {message: "Could not continue the paused turn: …", continued: false}` ends the turn, so waits on it return; a yes logged just before a restart whose continuation never started (no turn since) gets the same `session.turn.incomplete` when the session is loaded again ("the daemon restarted before it started; …"; nothing starts on its own after a restart). **No** leaves the turn incomplete. (The turn's paused end is the last `session.turn.incomplete` it emitted; past 16 of them it is read from the log.)
     - **`wait`** answers `{status: "paused", pause: <seq>, reason, steps, additional_steps, text, error}` while the question is open; after a no, `incomplete`. **`wait {paused: <pause>}`** waits past that pause: through the question and, after a yes, the continuation turn, then answers its end (or `incomplete` after a no, or `timeout`).
     - **The reviewer** answers a paused review at once (it does not wait past the pause): the review is pending, not failed, and the caller waits for you (a pipeline review stage goes `waiting`); the merge is refused with "the review is paused at max_steps, waiting for you: continue it in session <id>, then Check/Merge again". The paused verdict keeps its `session`, `pause` and the task's `commit`; the next Check or Merge of the same commit takes that reviewer up again (`project::resume_review`: still paused, still pending; past a yes, its continuation's verdict) instead of starting a new review (`project::review_or_resume`; `self.eval` does the same for a paused review of the same commit in its session).
   - **Who may call it:** a plugin that lists it in its manifest (the tasks plugin, optionally). There's no capability flag yet; one comes when a WASM plugin first calls it (phase 2).
6. **Self-hosting gets the same review.** With the factory on (the `sessions@1` slot is present) and a `[review]` in the repo's `.pdh/project.toml`:
   - **`self.eval` runs the review** once the eval gate passes. Its title and summary are the branch's commit messages since the main checkout's branch.
   - **The verdict comes back with `self.eval`'s result,** and is logged as `selfhost.review`, so it's in front of the human before `self.merge` asks for approval.
   - **A verdict that blocks** is kept with that commit's pass. `self.merge` and `self.upgrade` then refuse, logged as `selfhost.refused` with the reason.
   - **Factory off but a `[review]` present:** `self.eval` says "review skipped: … the factory patch is off" in its result rather than skipping silently.
   - **The review runs in `self.eval` rather than `self.merge`,** because `self.merge` asks the human before it runs: a review there would come after the decision.
7. **A shared runner.** `runner.rs` holds `selfhost`'s command runner (streaming lines, a timeout, kill on timeout). `self.*` and the checks both use it.

## Consequences
- **No kernel or WIT change.** The protocol is unchanged (a `ui.command` named `check`, a `task.check` tool).
- **The checks run on the host,** like PDH's eval gate always has. They run only after a human presses Merge or Check, or approves `task.merge`. Phase 3 runs them in a container.
- **Not done:**
  - streaming check output into the GUI (it goes to the log file and the note);
  - a capability gate on `sessions@1`;
  - running review and checks in parallel.

## Addendum (2026-12-06): eval checks and deploy steps

- **`[checks] eval`** runs after lint, in the task's worktree, like the
  other checks: a repo's own evals, separate from PDH's eval gate.
- **`[[deploy]]` steps** run after a merge (`task.merge`, the Tasks page's
  Merge, `self.merge`) in the main checkout, in order: `name`, `run`
  (commands), `paths` (prefixes; the step runs only when the merge changed a
  file under one, empty: always), `notice` (said when it ran, `{repo}` = the
  checkout) and `timeout_s`. They run in the background, one deploy at a
  time per daemon, and stop at the first failure. The merge is done either
  way: a failed deploy doesn't undo it, it is reported. The merged task is
  saved (note `merged; deploying in the background: <steps>`) before the
  deploy starts, so its outcome is the last word. A deploy runs in the
  scope of the plugin that merged (the session's tasks or self-host
  service): disposing it (the session ends, a refresh, a daemon handover)
  cancels a running step, and no `project.deploy.finished` is logged.
- **Events:** `project.deploy.started {repo, before, after, steps, source}`
  and `project.deploy.finished {repo, after, source, passed, ran, skipped,
  results, notices}`. A task's note says how it went (`merged; deployed:
  …` or `merged; deploy failed at <step>: …`); `self.merge` answers with
  `deploy` (what started, or null).
- **Trust:** like the checks, the steps come from the main checkout's
  `.pdh/project.toml`, after the merge, which a human approved.
- PDH's own file rebuilds the plugins (`just plugins`) when plugins or the
  WIT changed; when crates or clients change it only announces the upgrade
  (the daemon step has no `run`: it says to hand over with `pdh upgrade
  --from` or self.upgrade). The running daemon is not replaced.

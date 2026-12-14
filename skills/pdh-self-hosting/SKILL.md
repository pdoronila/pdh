---
name: pdh-self-hosting
description: How to change PDH itself safely — work in a worktree, test with self.check, prove it with the eval gate (self.eval), get a human's approval, then merge (self.merge) or hot-swap the running daemon (self.upgrade) without losing sessions. Load before editing PDH's own source.
---

# Changing PDH from inside PDH

You are running inside the program you are about to change. Every change goes through the same loop; the tools refuse a step taken out of order. Never work around a refusal. If something refuses, read why and fix the cause.

## Before you start

- You need a self-improvement agent (`/agent self-improve`). The `self.*` tools refuse otherwise. The agent comes only with a PDH built from its source (`just dev`, `cargo build`): release builds leave self-hosting out (ADR 0043), so there it says "self-hosting is not in this build". That agent has limits per task and per day. When the task budget runs out, the human is asked whether to extend it; if you still get `budget exceeded`, they said no (or it is the hard daily limit): stop and report what's done and what's left.
- Read `CLAUDE.md` and `docs/design.md` (Kernel section) for kernel work. The kernel (`crates/pdh-kernel`) has a 5,000-line budget, excluding tests; new kernel features need an ADR in `docs/adr/`. Scope disposal and remount ordering need proptests.

## The loop

1. **Branch in a worktree.** Delegate the implementation with `agent.run` and `worktree: true`. Give the subagent complete instructions: what to change, which files, which tests to add, that it must commit, and the build rules below. It works on its own branch (`pdh/sub-…`) and returns `workspace`, the worktree path. Never edit the main checkout directly. Your own file tools only reach your session's workspace (the main checkout), so all work in the worktree goes through `agent.run`.
   **Build rules** (yours and every subagent's; put them in each `agent.run` task):
   - Before `self.check`, run only targeted checks for what you changed: `cargo nextest run -p <crate> -E 'test(<name>)'` for the tests you touched or added, `cargo clippy -p <crate> --all-targets -- -D warnings` for the crates you touched. Don't run `cargo nextest run --workspace` or the heavy `pdh-daemon` suites (`self_hosting`, `creator`, `eval`, `pipeline`): `self.check` runs them, once per commit.
   - Never set `CARGO_TARGET_DIR`, least of all to the main checkout's `target/`. Each worktree has its own `target/`; pointing at another one waits on that checkout's cargo lock and fights its builds.
   - Run long commands on their own. Chaining them behind `;` and `| tail` or `| grep` hides where the time went and what cargo said.
   - Don't edit versions. When the change touches shipped code (crates/, clients/, proc-plugins/, plugins/, plugins-proc/), add a changeset `.changes/<name>.md` naming each target and its level (`workspace: minor`, `<plugin>: patch`; patch for fixes, minor for features or behaviour changes) plus a changelog line; `just changes-check` verifies it. Details: CLAUDE.md, Rules → Versions.
2. **Test:** `self.check {worktree}`. It runs the tests there (`cargo nextest run --workspace` by default), scoped to what the commit changed: the crates it touches plus their reverse dependencies (`--workspace` becomes `-p …`). The root `Cargo.toml`, `Cargo.lock`, `.config/`, any file outside a crate (docs, skills, plugins, …) or a non-`.rs` file inside one (other than its own `Cargo.toml`) runs the whole workspace; changesets (`.changes/`) count for nothing, so a commit of only changesets runs no tests; the result's `scope` says which and why. Results are cached per commit: checking the same commit again returns the recorded result (`cached: true`) without running anything; `fresh: true` reruns, `scope: "workspace"` runs everything. Don't run the full workspace suite yourself before `self.check`; it does that work, once per commit. If it fails, send a subagent back into the same worktree: `agent.run` with `worktree` set to the `workspace` path (not `true`, which makes a new one) and a task that quotes the failing output. It continues on that branch and its changes are committed when it finishes. Then check again. The worktree must be clean (committed); the tools judge commits, not loose files.
3. **Gate:** `self.eval {worktree}`. This builds the worktree's HEAD, runs that build's eval suite (tasks on fixture repos plus golden recorded sessions) against the trusted baseline in the main checkout's `evals/`, and applies the thresholds in `evals/gate.toml` (ADR 0012).
   - With the software factory on and a `[review]` in `.pdh/project.toml`, a passing gate is followed by a reviewer session; its verdict comes back as `review` in the result. Read the findings. If it blocks, `self.merge` and `self.upgrade` refuse: fix the findings in the worktree, then `self.check` and `self.eval` again.
   - `passed: false` lists regressions. "now fails" means a task the old build finished now doesn't. "steps" or "tokens" means the agent got slower or more expensive. "golden diverged" means PDH now asks for different tools. Fix the cause in the worktree and run `self.eval` again.
   - Never edit `evals/`, `evals/baseline.json` or `evals/gate.toml` in the change being judged; the gate reads them from the main checkout anyway. If a change is meant to alter behaviour, say so to the human: re-recording the baseline is a separate, reviewed commit.
4. **Ask for approval** with a short summary: what changed (diff stat, files), `self.check` results, the gate summary and score table, risks. Then call one of:
   - `self.merge {worktree}`: fast-forwards the main checkout's branch to the evaluated commit. The human may have uncommitted work in the main checkout; that is fine unless it touches the same files (then they commit or stash it). If the main branch has moved on, rebase the worktree's branch onto it (via `agent.run` in that worktree), then `self.check` and `self.eval` again;
   - `self.upgrade {worktree}`: hands the running daemon over to the evaluated build when your turn ends. It works after `self.merge` too: the task list removes a merged worktree, so the worktree path is gone by then, and `self.upgrade` uses the commit `self.merge` recorded (a second `self.merge` refuses: nothing left to merge). Don't run `self.check` or `self.eval` on a merged worktree; they need it on disk.

   Both are guarded: a human must approve them, and they refuse without a passing `self.eval` for that exact commit (and an unchanged build).
5. **After an upgrade:** your turn ends, the daemon waits until every session is idle, then the new daemon takes over the socket and resumes every session from its log, yours included, with full history (ADR 0013). In your next turn, confirm with `pdh daemon info` (via shell, if you have it) or by the `daemon.handoff.finished` event: `upgraded_from` is the old pid, and `binary_hash` is the build you evaluated.

## GUI changes

A UI feature is for the GUI and the TUI both. Before adding code to `clients/`, read CLAUDE.md's rule on UI features and ADR 0045: panels are view trees, behaviour goes in `crates/pdh-client`, and the clients only draw. Say in your summary how each client reaches the feature.

The native client is `clients/gui` (GPUI, macOS). `self.check` runs its GPUI tests when the change touches `pdh-gui` or a crate it depends on (or runs the whole workspace); add tests there for behaviour. To see how a change looks, call `ui.screenshot {worktree}` with the worktree's path: it builds that worktree's `pdh-gui`, opens it with `--preview` on the running daemon showing a session (default: the calling one; `session`, `size` and `wait_s` change it), and returns the window as an image. Preview mode writes no `gui.json` and sends no notifications, so it never disturbs the human's own window. Compare against a screenshot taken before the change, and say what you saw in your summary.

After `self.upgrade`, the build's `pdh-gui` and `pdh-tui` are kept next to its `pdh`, and the human's running GUI shows **New build · Restart**; tell them to click it (sessions and layout carry over).

## When things go wrong

| You see | Meaning | Do |
| --- | --- | --- |
| `self.* tools need a self-improvement agent` | wrong agent | `/agent self-improve`, or ask the human |
| `the worktree has uncommitted changes` | loose edits | commit in the worktree |
| `self.check` returns a cached result for a flaky failure | the failure was recorded for this commit | `self.check {worktree, fresh: true}` |
| `not a worktree of …` / `work in a worktree` | wrong path | use the `workspace` from `agent.run` (`~/…` and absolute paths both work) |
| `… is outside this session's workspace` | a file tool was given a worktree path | `agent.run` with `worktree` set to that path, and let the subagent edit |
| `uncommitted changes to files this merge changes: …` | the human's work in the main checkout overlaps | ask them to commit or stash those files, then `self.merge` again |
| `self.merge: the review blocked it: …` | the factory's reviewer found problems | fix them in the worktree via `agent.run`, then `self.check` and `self.eval` again |
| `… has moved on: it has N commit(s) …` | the main branch got new commits | rebase in the worktree via `agent.run`, then `self.check`, `self.eval`, `self.merge` |
| `self.eval` stage `build` failed | it doesn't compile | fix and commit |
| gate `passed: false` | it makes PDH worse | fix the regression; don't touch `evals/` |
| `needs a passing self.eval for commit …` | new commit since the eval, or no eval | run `self.eval` again |
| `daemon.upgrade.failed` in the log | the new daemon didn't come up | the old daemon kept running with every session; read the reason (`$PDH_HOME/daemon.log`), fix, re-eval |
| `budget exceeded (day …)` / `(session …)` | daily hard limit, or the human declined to extend the task budget | stop and report; a human decides |
| approval denied | the human said no | stop; ask what they want instead |
| `ui.screenshot`: `screencapture failed` | no Screen Recording permission | ask the human to grant it to the app that started the daemon (System Settings > Privacy & Security), then retry |
| `ui.screenshot`: `pdh-gui did not build` | the GUI doesn't compile | fix it like any build error |

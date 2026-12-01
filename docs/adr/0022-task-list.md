# 0022: A global task list that merges subagent work

Status: accepted (2026-11-22). Amended by ADR 0037 (Tasks is a sidebar page; session todos).

## Context
`agent.run` subagents commit to `pdh/sub-*` branches in `$PDH_HOME/worktrees/<id>/<repo>`, and nothing tracked them after the call returned. Work piled up unmerged: eight worktrees at the time of writing, two of them whole GUI features (the Trajectory tab, the terminal panel) that looked missing until someone merged them by hand. `just clean-worktrees` removes only what is already merged.

## Decisions
1. **A native plugin, `tasks`** (`crates/pdh-daemon/src/tasks.rs`), in the `coding` profile (codemax sessions too, ADR 0025).
   - **Why native:** it runs git in the main checkout and touches worktrees under `$PDH_HOME`, also when a session's commands run in the container sandbox. That is the same reason `terminal` and `selfhost` are native.
   - **Shared git code:** the helpers it shares with `self.merge` moved to `crates/pdh-daemon/src/git.rs`.
2. **Tasks are global by storage:** one JSON file each in `$PDH_HOME/tasks/`, written atomically.
   - **Each session's instance:** reads the same folder and watches it, so a task finished in one session redraws in all of them.
   - **Writes:** every write logs `task.changed {id, status, title}` in the session that made it. Merges log `task.merged {id, commit, into, fast_forward}`, discards `task.discarded`, gates `task.gate`.
3. **What becomes a task:**
   - **Subagents:** `subagent.started` → pending (id `sub-<id>` from the branch; repo and base branch from the parent's checkout). `subagent.finished` → done or failed, with commit, files and summary.
   - **The agent's own work:** `task.add {title}` / `task.done {id, summary, failed}` / `task.list`, allowed by policy.
   - **`task.list` is per session:** it lists the tasks this session added and its subagents' (those it started, or the one it is). Other sessions' tasks come only with `all: true`, each marked with its session and a note that they aren't this session's to continue. Without this, a model saw another session's pending task as its own work and took it up (a session on a local model, 2026-11-24).
   - **Old work:** on mount, `pdh/sub-*` worktrees under `$PDH_HOME/worktrees` that no task knows are imported (done, or merged if already in base).
4. **Merge** is a button (a human click) or `task.merge` (guarded: a human always approves).
   - **Refusals:** a worktree with uncommitted changes; a main checkout on another branch than the task's base; uncommitted work in the checkout that touches the files the merge changes.
   - **How it merges:** a fast-forward if possible. Otherwise `git merge-tree --write-tree` decides: clean → `git merge --no-ff -m "Merge task: <title> (<branch>)"`; conflicts → the task lists the files and offers **Ask agent to rebase**, which submits (or queues, ADR 0021) a message asking for an `agent.run` in that worktree.
   - **The eval gate:** a repo with `evals/baseline.json` (PDH itself, Phase 10) first builds and gates the branch with `selfhost::judge`. The task shows "running the eval gate…", and a regression blocks the merge with the reason on the task.
   - **After a merge:** the worktree, its `<id>` folder and the branch are removed. A branch merged by other means (by hand, `self.merge`) is noticed on the next redraw and marked merged.
   - **Discard** asks once, then force-removes the worktree and the branch. **Clean up** and **Dismiss** handle tasks with nothing to lose.
5. **The view is region `global`** (new, beside `right|bottom|status|main` from ADRs 0014 and 0017).
   - **Its title carries the count** ("Tasks 3": running plus ready to merge).
   - **GUI:** a header button opens it in a panel beside the chat, drawn by the usual view-tree renderer. **Open session** is the new action kind `open-session`.
   - **TUI:** the Panels tab already shows every view; `/tasks` jumps there.

## Consequences
- **No kernel, WIT or protocol change.** `Region::Global` is a client-side value.
- **Natives use `$PDH_HOME`** unless the slot sets `config.home` (tests do).
- **The GUI draws the current session's `global` view.** A session without the slot shows no Tasks button until "⟳ Refresh profile" adds it (every session reads the same store, so any session's view is the whole list).
- **Not done:**
  - tasks for whole turns;
  - merging into a branch other than the one the checkout is on;
  - a history view of merged and discarded tasks beyond the last five.

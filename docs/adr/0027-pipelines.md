# 0027: Pipelines: declared stages run as one unit, from the log

Status: accepted (2026-11-23). Phase 2 of `ROADMAP.md`.

## Context
- **Phase 1 (ADR 0026) gave the factory its gate:** per-repo checks, a reviewer, and `sessions@1`.
- **Work still needed someone to drive each step:** ask for a change, press Check, read the review, ask for fixes, merge.
- **A pipeline is that sequence written down once:**
  - it's started with one request;
  - it can loop back on failures;
  - it fans out over planned tasks;
  - it stops for a human only where you said so;
  - it survives a daemon restart.

## Decisions
1. **The engine is native, and pipelines are data.** `pdh.pipeline` is compiled into the daemon, like `tasks` and the reviewer gate.
   - **Why not WASM:** a WASM service holds one instance lock for the whole of a call, so an hour-long stage would freeze it, its view and its buttons.
   - **What stays reloadable:** a pipeline is a TOML file (`pipelines/`, `$PDH_HOME/pipelines`, `<repo>/.pdh/pipelines`) or an inline definition. It reloads without a rebuild.
   - **Keeping a WASM engine possible:** the engine's state is its log events, so a WASM engine could take over from the same log later (the roadmap's option B).
2. **The format** (`pipeline/def.rs`):
   - **`[pipeline]`:** `description`, `input`, and `limits {stages ≤ 100, fan_out ≤ 16, minutes ≤ 1440}`.
   - **`[[stage]]` fields:**
     - `id`, `kind`, `agent`, `profile`, `prompt`;
     - `output` (`text` or `json`, where json takes the answer's last fenced JSON block);
     - `timeout_s`, `for_each`, `on_fail {goto, max ≤ 10, say}`, `when`;
     - `pipeline` and `input`, for a stage that runs another pipeline.
   - **Kinds:** `agent`, `implement`, `check`, `review`, `gate`, `merge` and `pipeline`.
   - **Templates:** `{{input}}`, `{{item}}` and `{{stages.<id>.<field>…}}`. A path with no value fails the stage that uses it.
   - **`when`:** `always`, or `<path> == / != '<value>'`. Nothing more.
   - **Validation before a run starts:**
     - ids unique, and references only to earlier stages;
     - `goto` only backwards, and only to an agent or implement stage;
     - one `for_each` per pipeline;
     - check, review and merge only after an implement stage;
     - every limit;
     - agents limited by the slot's `allowed_agents` (default: all but `self-improve`).
3. **Stages go through services:**
   - **`agent`:** `sessions@1.start {notify: false}`, then `wait`, in the repo.
   - **`implement`:** a new worktree and branch (`subagent::new_worktree`), then a session there. Its end is committed and reported with `subagent::commit_since`, and the engine emits `subagent.started` and `subagent.finished`, so the task list tracks it as a task (with the run's repo and base).
   - **`check` and `review`:** `tasks@1.check {id, only}`, the same gate as the Tasks buttons. The tasks plugin now records passes per part (`passed {commit, project, parts}`), so a merge reuses a check or review that passed for the same commit and project file.
   - **`merge`:** `tasks@1.merge`, which still runs the eval gate where the repo has one.
   - **`gate`:** `tool-registry@1.ask {guarded: true, call_id: "pipeline:<run>:<stage>:<n>"}`, which is the approval bar. Cancelling a run answers a waiting gate, so no approval is left up.
   - **`pipeline`:** a child run, nested at most 3 deep.
4. **Loops:** when a stage fails and has `on_fail`:
   1. the engine renders `say`, which can include the failure (`{{stages.check.failed}}`, `{{stages.review.findings}}`);
   2. sends it to the `goto` stage's own session (`sessions@1.send {notify: false}`), so that stage keeps its context;
   3. waits for that exact turn, because `send` now answers the turn number and `wait {turn}` waits for that turn;
   4. resets the stages in between, and continues.

   After `max` retries, the run fails.
5. **Fan-out:** `for_each` names a list (usually a plan stage's JSON). The stages from there up to the next gate or merge run once per item, at most `fan_out` at a time. A gate or merge after that acts on every item's task.
6. **State is the log.** The engine logs:
   - `pipeline.run.started {def, input, repo, base, depth}`;
   - `pipeline.stage.started` and `pipeline.stage.finished` (with `status` and `result`);
   - `pipeline.stage.retry` and `pipeline.stage.reset`;
   - `pipeline.gate.waiting` and `pipeline.gate.resolved`;
   - `pipeline.stage.waiting {run, stage, item, session, reason, steps, pause}`: the stage's session paused at `max_steps` (`sessions@1.wait` said `paused`, ADR 0026). The stage shows ⏸ and the run card says "Waiting for you: continue `<stage>` (paused at N steps)". It then waits (`wait {paused}`, looking again every 10 s) with its stage and run deadlines stopped (`pipeline.cancel` still stops it): a yes logs `pipeline.stage.resumed {run, stage, item, session, pause}` once the continuation is under way (the stage is `running` again), and the stage's deadline goes on with the time it had left, as does the run's (the run's `limits.minutes` excludes the time any of its stages spent paused, folded from the `waiting`/`resumed`/`finished` events' times, so a pause across a restart counts too; a resumed run's clock starts again); the stage completes with the continuation's answer. A no fails it as `incomplete` (retryable). A **review stage** whose review paused (`tasks@1.check` gives `review.paused`) does the same on the reviewer's session instead of failing (no on_fail loop), then checks again, which takes up that reviewer's verdict (ADR 0026). Added 2026-11-29;
   - `pipeline.run.finished` and `pipeline.run.cancelled`.

   `Runs` folds those events live and on mount. A stage the log says is done is never done again.
   - **On a restart,** an agent or implement stage (also one `waiting` on a paused session) waits on its session again, a gate asks again, and a check runs again.
   - **A resumed run** first waits for the session's services to mount.
7. **Starting and seeing runs:**
   - **Tools:** `pipeline.list`, `pipeline.run {name | definition, input, repo?}`, `pipeline.status` and `pipeline.cancel`. Main's policy allows `list`, `status` and `run`.
   - **`/pipeline <name> <input>`** (a `command@1`).
   - **The Pipelines tab** (`ui@1`, region `main`): a Run form (which also takes an inline `definition`), then one card per run, with a badge per stage, buttons to open each stage's session, what it waits for, why it stopped, and Cancel.
8. **The factory patch** adds the `pipeline` slot. Without it, nothing changes.
9. **Stage sessions are children.** A run's sessions (its agent and implement stages, and each review) are started as children of the session hosting the run, through `sessions@1.start {child: true}`.
   - **In the sidebar,** they nest under the hosting session instead of piling up at the top level.
   - **Approvals:** what they ask for shows in that session's approval bar, as subagents' requests do.
10. **Where runs show.** The Pipelines view is in the `global` region, beside Tasks, under one header button ("☑ Tasks n · Pipelines m"). The panel has a tab for each view. Every session's view lists the runs it hosts, plus other sessions' runs (from `$PDH_HOME/pipeline-runs/<run>.json`), each with **Open the session running it**. Other sessions' runs redraw within about 2 s of changing: the view watches that folder.
11. **One mode for every session.** The header's ask or auto (Shift-Tab, the chip) is `default_mode` in `settings.toml`.
    - **New sessions** start in it. That includes pipeline stages and reviews, unless codemax starts them in plan mode.
    - **Open sessions** switch to it: an idle one at once, a busy one when its turn ends (`Running::set_mode`).
    - **Plan stays per session:** a session in plan mode keeps it, and `default_mode = "plan"` is refused.
12. **Retry goes on from where a run stopped.** A failed or cancelled run has **Retry** (also `pipeline.retry`), in the view of the session hosting it and in other sessions' views. Other sessions send it to the host through `sessions@1.command`, which is not a tool.
    - Retry logs `pipeline.run.retried {resume, reset}` and drives the run again. Stages that are already done are skipped, as on a restart.
    - **Resume:** a failed agent or implement stage whose session still exists picks that session up:
      - a turn still running is waited for;
      - if the stage failed because its turn broke (a model error or a timeout) and the session has a finished turn since, that answer is used (you carried on there yourself);
      - otherwise the session is sent a message to carry on, with why the stage failed.
    - **Reset:** any other stopped stage runs again. On_fail attempts start over.

## Consequences
- **No kernel or WIT change.** `sessions@1`'s `send` and `wait` gained the turn number, as an additive change.
- **Fixed along the way:**
  - A worktree's uncommitted changes went unnoticed, because git's trimmed `status` output made `M b` look like nothing. This affected `agent.run` too.
  - A task file's temp file could be renamed away by a second writer.
- **Shipped pipelines:**
  - `issue-to-pr`: spec, plan, fan-out implement, check and review loops, approve, merge;
  - `fix`: implement, check, review, merge.
- **Not done:**
  - **A child pipeline isn't resumed on its own** after a restart; its parent stage starts it again.
  - **No PRs or CI yet** (phase 4).
  - **Stages run on the host** (containers are phase 3).
  - **The engine is native,** so it isn't hot-swappable.

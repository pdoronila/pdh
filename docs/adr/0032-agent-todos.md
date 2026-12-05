# 0032: Agent todos: agents propose work, people triage it in the task panel

Status: accepted (2026-11-28; proposed 2026-11-27). See **As built** at the end. Builds on ADR 0022 (task list), 0023 (main session, `sessions.start`), 0018 (session modes), 0026 (factory). Part of PDH improving itself, and the repos it works on. Amended by ADR 0037 (Tasks is a sidebar page; session todos).

## Context
- Agents notice things outside their task: a regression unrelated to the change (the Apple container test failing under load), a follow-up worth doing, a finding that needs more thought. Today that lands in a closing message and is lost, or in `memory.save`, which is for facts, not work.
- **What exists** (ADR 0022, `crates/pdh-daemon/src/tasks.rs`):
  - `Task` (:86) with `kind` Subagent | Agent and `Status` pending, done, failed, merging, merged, discarded. One JSON file per task in `$PDH_HOME/tasks/<id>.json`; every session watches the folder and redraws the global `pdh.tasks` view.
  - `task.add {title}` (:1426) already makes a free-standing `Agent` task: a title only, no context, no repo; its card offers only Dismiss.
  - Buttons are view-tree `button` nodes; `Ui::command` (:1506) answers `{note}`, `{submit}`, `{action: {kind: "open-session"}}` or null.
  - Starting work: `DaemonOrchestrator::start` (`server/sessions.rs:684`, the `sessions.start` tool) creates a child session and submits a task, but takes no mode. `session.mode_submit {session_id, mode, text}` starts a turn in `ask | auto | plan`; the GUI uses it for `/plan`.
  - Memory's `project` scope keys by workspace path (`plugins/memory/src/lib.rs`, `project_key`).

## Decisions
1. **A todo is a task of a new kind.** `kind: Todo` in the same store and panel, so there is one place for work. New fields (all optional except title and context):
   - `context`: Markdown. What was seen, where (files, test names, log excerpts), why it matters.
   - `prompt`: a ready-to-run prompt for the session that will do it.
   - `category`: `regression | finding | follow_up | idea`.
   - `repo`: the git root of the proposing session's workspace (PDH's own repo for self-improvement). `source_session` and `source_turn` link back.
   - `occurrences`: how many times it was proposed (decision 3).
   - `resolution`: who triaged it, when, and the reason (for Deny).
   - Statuses for todos: `proposed` → `accepted` (a session was started; `child_session` set) → `done`; or `researching` (a plan-mode session was started); or `denied`; `deleted` removes the file.
2. **`task.propose` is the agent's tool.**
   - Input: `{title, context, prompt?, category, repo?}`. Without `repo`, the session's workspace git root.
   - Allowed for every agent in the coding and main profiles, including the factory reviewer (read-only agents may propose; proposing changes nothing but the task store).
   - Limits: at most 3 proposals per turn and a 4 KB `context` cap (longer context is cut with a marker); over the limit the tool answers with an error the model can read.
   - Tool guidance (prompt section) says when to propose: a failure unrelated to the current task, work the user set aside, a follow-up the agent would otherwise only mention in its closing message. Not for the task in hand.
   - `task.add` stays as it is (a note for the current session's own work).
3. **Duplicates merge.** A proposal whose normalised title matches an open todo (`proposed` or `researching`) in the same repo is not a new todo: `occurrences` goes up, the new context is appended under a dated heading, and the tool answers with the existing id. A `denied` todo with the same title answers "denied before: <reason>" so agents stop re-proposing it.
4. **Triage in the task panel.**
   - A **Todos** section (above Done) shows proposed and researching todos for the current session's repo first, then other repos, newest first; the header count includes proposed todos.
   - A card shows: title, category badge, repo, occurrences when above 1, source session (link), age, the context (collapsed, expandable) and the prompt.
   - Buttons:
     - **Start**: starts a new session in the todo's repo with the prompt (or title and context when there is no prompt), in the user's default mode; status `accepted`, `child_session` set; the GUI opens it.
     - **Plan**: the same, in plan mode, with "Research this before anything is built" ahead of the prompt; status `researching`. The plan session's `plan.submit` shows in its Plan tab as usual.
     - **Edit**: a form to change the title and prompt before Start or Plan.
     - **Deny**: asks for an optional reason; status `denied`.
     - **Delete**: removes it (asks once, like Discard).
   - A todo's session finishing doesn't close the todo; the user marks it **Done** (or the agent with `task.done`).
5. **The daemon starts the session.** `Ui::command` gains a `start` result: the tasks plugin asks the daemon (through the orchestrator service) to create a session with `{workspace, title, prompt, mode, agent?}`; `DaemonOrchestrator::start` gains an optional `mode` and uses `session.mode_submit` semantics for the first turn. The UI then gets `{action: {kind: "open-session", session_id}}`. No client creates the session itself, so the TUI and GUI behave the same.
6. **Events and visibility.** `task.proposed`, `task.triaged {action, reason?}` go on the proposing or triaging session's log. `task.list {todos: true}` returns open todos for the session's repo, so the main session (ADR 0023) can triage on request. The TUI lists todos in its Panels tab with the same buttons (its existing button handling).
7. **Self-improvement and other repos are the same feature.** A todo's `repo` decides where its session runs; PDH's own regressions are todos with PDH's repo. Nothing is special-cased.

## Consequences
- One store and one panel for all work; the panel grows a section, and the header count includes proposals.
- Agents get a cheap way to hand work forward instead of drifting into it, which also keeps turns on task.
- Spam is bounded by the per-turn limit and duplicate merging; denied todos stay on disk so the "denied before" answer works.
- Old task files stay valid (new fields optional, `kind` defaults as before).

## Phases
1. **Store and tool.** Decision 1, 2 and 3: `Todo` kind and fields, `task.propose` with limits, duplicate merging, "denied before", `task.list {todos}`, events, policy entries, tool guidance. *Done when:* unit tests cover propose, limits, duplicates, denied, list by repo, and old task files still load.
   **Done.** `Kind::Todo`; statuses `proposed`, `accepted`, `researching` and `denied`; fields `context`, `prompt`, `category` (`Category`), `source_turn`, `occurrences` and `resolution` (`Resolution {action, by, at, reason}`), all optional with defaults. The todo's repo uses the existing `repo` field and the proposer the existing `session` field. `task.propose {title, context, category, prompt?, repo?}`:
   - `repo` defaults to the workspace's git root.
   - At most 3 per turn, counted from `session.user`.
   - `context` is cut at 4 KB with a marker.
   - Duplicates merge through `propose`: same normalised title (`normal_title`), same repo, open. `occurrences` goes up, and the context is appended under "Seen again <date> (session …)".
   - A denied title answers "denied before: <reason>".
   - Each new or merged todo emits `task.proposed`.
   - `task.list {todos: true}` lists open todos for the repo, newest first.
   - Policy: `allow` in coding and main and in the factory reviewer, which also gets the tool.
   - The tool guidance is the tool's description: when to propose and what to put in it. That avoids a prompt section that every session would pay for.

   Tested by the unit tests (propose new, merged, other repo, closed, denied; the context cut; categories and titles; the list by repo; old task files) and `tasks::agents_propose_todos_with_limits_merging_and_denied_before` (a real session: three filed, the fourth refused, a merge and "denied before" in the next turn, the todos listed, events).
2. **Starting sessions.** Decision 5: `DaemonOrchestrator::start` with `mode`, the tasks plugin's `start` path. *Done when:* a test starts a todo in plan mode and in the default mode and the new session's first turn has the prompt and mode.
   **Done.** `orchestrator::Start` gains `mode`, and `sessions.start`/`sessions@1` take it too. `DaemonOrchestrator::start` sets the mode with `configure` before it submits the task, as `session.mode_submit` does.

   The tasks plugin gets the daemon's orchestrator directly (natives: `TasksPlugin::orchestrator`), so it needs no `sessions@1` slot. Its `start` and `plan` commands:
   - start a top-level session in the todo's repo (the current workspace if the repo is gone), on the default profile, titled after the todo;
   - give it the prompt as the first turn, or the title and context when there is no prompt (`todo_task`). Plan puts "Research this before anything is built." ahead of it and runs in plan mode;
   - mark the todo `researching` or `accepted`, with `child_session` and a `resolution`, and emit `task.triaged {action, session}`;
   - answer `{action: {kind: "open-session", session}}`, which the GUI and TUI already open.

   In a session without a daemon (in-process runs) the buttons say so. Tested by `tasks::a_todo_starts_its_session_in_plan_codemax_or_the_default_mode` (through the daemon: Plan's session starts in plan mode with the research line and the prompt, Start's in the default mode with title and context, both in the todo's repo, and the store shows each todo's status and session).
3. **Panel.** Decision 4 in the tasks view tree, the GUI and the TUI: Todos section, card, Start, Plan, Edit, Deny (with reason), Delete, Done. *Done when:* view-tree tests for each button's result, GUI tests that Start opens the new session, and the TUI lists todos.
   **Done.** The tasks view has a **Todos · n** section above Done (`tree_full`, `todo_card`): open todos (proposed, researching), the session's repo first, then the others, newest first in each. A card shows:
   - badges for the category, "researching" and "seen N times";
   - repo, source session and age;
   - the context as a collapsed row (its first line; expand for all of it) and the prompt.

   The card's buttons:
   - **Start** and **Plan**, only while proposed;
   - **Edit**, which opens a form for title and prompt (`edit:<id>` saves);
   - **Deny**, which opens a form with an optional reason (`deny:<id>` denies);
   - **Delete**, which asks once (Yes, delete / Keep) and then removes the file;
   - **Done**;
   - Open session and Open source session.

   A form's submit names its todo in the command (`edit:<id>`), since form args are only its fields. Open forms are per session (`Shared.forms`). Deny, Delete and Done log `task.triaged`. The header count (`Tasks n`) includes proposed todos.

   The GUI and TUI needed no code: they draw the tree, and the GUI already opens `open-session` results. Tested by:
   - `tasks::tests::todos_render_as_cards_above_done`, the golden tree `fixtures/views/todos.json`: order, card contents, the buttons per status, the forms, the delete confirmation and the count;
   - `tasks::todo_buttons_edit_deny_delete_and_done` (through the daemon: each button's result and the `task.triaged` events);
   - the GUI test `a_todo_start_button_starts_and_opens_its_session`;
   - the TUI test `the_panels_tab_lists_todos`.
4. **Wrap-up.** Status accepted with an "As built" section, CLAUDE.md line, plugin-authoring skill (`cargo pdh gen-skill`), and an eval task where an agent meets an unrelated failing test and proposes a todo instead of fixing it.
   **Done.** The eval task `todo-propose-calc` (fixture `evals/fixtures/todo-calc`) asks the agent to fix `sum_to` and run all the tests. `mirror_test.sh` fails for an unrelated reason (no network), and the script files it with `task.propose` instead of touching it. The check: `test.sh` passes, and `mirror_test.sh` is unchanged and still fails. `profiles/test/mock-coding.toml` mounts the tasks plugin and allows `task.propose`. The eval points every run's tasks plugin at the run's folder (`config.home`), so an eval agent's todos never reach your task panel, live runs included. Re-recording goldens for the new task brought back the token fixtures' 5.6 MB goldens, so tasks can now say `golden = false` (ADR 0031's two fixtures do). CLAUDE.md has a todos line. The plugin-authoring skill covers view nodes and tool flags, not first-party tools, so it needed nothing new (`cargo pdh gen-skill --check` passes).

## Agents manage todos
Filing was not enough: an agent that finished a todo's work could not close it, and only the panel's buttons could edit, deny or delete one. Agents now have the same triage as the buttons (one code path, `Shared::resolve_todo`, `edit_todo`, `delete_todo` in `tasks.rs`, used by `Ui::command` too), with no approval since they only write the task list:
- `task.done {id, summary?}` on a todo marks it done and records who closed it (`resolution` with action `done`, the session, the time, the summary as the reason) and logs `task.triaged`. `failed: true` is refused for a todo.
- `task.update {id, title?, context?, prompt?, category?, status?, reason?}` (todos only) edits a todo (`task.triaged {action: "edit"}`, also for the panel's Edit) and triages it: `status: done`, `denied` (with a reason; the title is then answered "denied before") or `proposed` (reopen: action `reopen`, its session forgotten).
- `task.delete {id}` (todos only) removes it, like the panel's Delete.
- `task.list {todos: true, repo?}` lists the todos of `repo` if given, else of the workspace's repo, or of every repo when the workspace is not in a git repo (the main session sees them all). It includes started todos (accepted, with `child_session`), so the session doing one can find it; `status: "all"` adds done and denied ones.
- Transitions an agent may make (the panel's buttons are not limited): done from proposed, researching, accepted or done (a second summary); denied only from proposed, researching or accepted; reopen (`proposed`) only from done or denied, or from a started todo whose lock is stale. A `task.update` with no usable field (blank `title`/`context`, an unknown category, and no `prompt`) and no status answers "nothing to change". A present `prompt` counts as an edit even when it is empty: an empty `prompt` clears the todo's prompt.
- The lock: a started todo (accepted or researching) whose `child_session` the daemon lists and is not stopped is being worked on, so an agent's deny, reopen (which would forget the session and could start it twice) or `task.delete` is refused, naming the session, unless the input has `force: true` (for when the user asks). Edits and done stay allowed. With the session gone (stopped, or a daemon without it) the lock is stale and nothing is refused; in-process sessions have no orchestrator, so nothing is locked there. The panel is never locked: a person can always triage.
- A todo's session is told in its first message to mark it done with `task.done {id}` when it finishes.

`profiles/coding.toml`, `main.toml` (which also gets `task.done`) and `test/mock-coding.toml` allow `task.update` and `task.delete`. Tested by `agents_manage_todos_done_edit_delete_and_reopen` (also the refused transitions and a blank edit), `a_reopened_todo_is_proposed_without_its_session` and `an_accepted_todo_is_locked_while_its_session_is_alive`.

## Open questions
- Should todos expire (e.g. proposed and untouched for 30 days)?
- Should the main session triage automatically (e.g. merge near-duplicates with a model), or only on request?
- Priority or severity field, or let the category and occurrences do that?
- Should the Todos section show denied todos somewhere (a collapsed "Denied · n"), so a denial can be undone from the panel?
- `task.propose` from a session without a git repo files the todo for the workspace folder; should such todos be refused instead?

## As built
All four phases are done; each phase's note above says what was built and how it was tested. Where the build departs from the decisions:
- The proposer is the task's existing `session` field and the todo's repo is the existing `repo` field. There is no separate `source_session`.
- The tool guidance is `task.propose`'s description, not a prompt section, so sessions don't pay for it on every call.
- The tasks plugin holds the daemon's orchestrator directly instead of calling `sessions@1`, which the coding profile doesn't mount.
- A form's submit names its todo in the command (`edit:<id>`, `deny:<id>`), because form args are only its fields.
- Open forms (Edit, Deny) belong to the session whose panel opened them.
- Delete reuses the task's `confirm_discard` flag to ask once.
- Eval runs keep their task list in the run's folder.

## Addendum: Codemax button
A proposed todo's card also has a Codemax button (command `codemax`): the daemon starts the todo's session like Start, with `Start.codemax = Some(true)` (ADR 0025), so it begins in plan mode on the plan model and implements on the implement model after approval. The todo becomes accepted with resolution `codemax`. Tested in `tasks::a_todo_starts_its_session_in_plan_codemax_or_the_default_mode` (the session's settings.json has codemax on; Start's follows the default). The mock model's config schema accepts the `models`/`mode_models` routing keys codemax writes on the model slot, and ignores them.

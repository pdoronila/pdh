# 0018: Session settings, plan mode, memory and standard skill folders

Status: accepted (2026-11-21). Decision 6's ordering is amended by 0019 (`session.mode_submit`).

## Context
Comparing PDH with Claude Code, Hermes, Orca and DeepSeek Harness showed four gaps in daily use:
- **Settings are frozen.** A session keeps the profile it was created with. Changing a budget, adding the `yes` patch or getting a new plugin (the Trajectory tab) meant a new session. There was no permission mode to switch.
- **No plan mode.** `/plan` was only a prompt. Nothing stopped edits, and there was no plan to review, edit and approve.
- **No memory** carried over between sessions.
- **Skills came only from PDH's own `skills/`.** The Agent Skills standard folders (`.agents/skills`, `.claude/skills`, in the workspace and the home folder) were ignored.

## Decisions
1. **Session settings** live in `sessions/<id>/settings.json`: `{source, patches, agent, mode, safe}`.
   - **One recompose:** the session's `profile.toml` is always built the same way: compose the source profile and patches, apply the agent (`agent::apply`), then apply the mode (`mode::apply`).
   - **`session.configure {mode?, patches?, toggle_patch?, agent?, refresh?}`** changes settings between turns. It rewrites the profile, reloads only the slots that differ (the existing profile reload) and logs `session.settings.changed {mode, patches, agent, models}`.
   - **`session.settings`** reads them. Agent switches go through the same path and still log `agent.switched`.
   - **Refresh** re-reads the source profile and patches, so new plugins reach old sessions.
   - **Older sessions** without a settings file build on their `profile.base.toml`.
2. **Modes** are a policy layer applied last:
   - **`ask`:** the profile's policy.
   - **`auto`:** `ask` rules dropped, default allow, `deny` rules kept.
   - **`plan`:** read-only. Reading, search, git status/diff/log, web, skills, memory and `plan.submit` are allowed; everything else is denied with a reason.

   Guarded tools still ask a human in every mode.
   - **Past `max_steps`:** `auto` sets the native tool-registry's `auto_continue`, so the registry approves the loop's `loop.continue` ask itself (`{approved: true, auto: true}`, nobody is asked) and the loop takes another batch. Not the loop's own config: a loop plugin's schema may reject the key (older loop-react builds, the loop template) (noted as `session.note {source: "loop", auto_continue: true}`); `ask` and `plan` still ask (added 2026-11-29).
3. **Models per mode:** the router's `mode_models = { plan = [...] }` replaces `models` for that mode. This is applied after the agent, so it wins over the agent's list, and `/model` still wins over both.
4. **Profiles can `extends` another profile.** The parent composes first and the child is a layer with patch merge rules (a cycle or more than 4 levels is an error).
   - **`default_mode`:** a top-level key that sets a new session's mode.
   - **`codemaxing`** is `coding` with Opus for plan mode and Sonnet otherwise, starting in plan mode. (Superseded by ADR 0025: codemax is now a per-session switch, and `codemaxing` is an alias for `coding` with it on.)
5. **Plan mode is the `plan` plugin**, a `service-plugin` that provides `tool@1`, `prompt-section@1` and `ui@1`.
   - **Tool and prompt:** in plan mode it offers `plan.submit {title, markdown}` and a prompt section.
   - **Plan files:** each plan is a Markdown file in its own folder (`$PDH_HOME/data/pdh.plan/<session>/plan-<n>.md`). The daemon passes the folder's host path as `config.data_path` so Edit can open it.
   - **The view:** the plugin emits `ui.view.updated` itself (region `main`: a "Plan" tab) and answers `ui@1 command` as `{result}`.
   - **Buttons:** Approve returns `[{action: mode}, {submit: the file as it is now}]`; Edit returns `{action: open}`; Send back returns `{insert}`.
   - **Events:** `plan.proposed` and `plan.approved` are logged.
6. **Results may be lists**, carried out in order, for commands and UI buttons alike. Clients now also apply UI button results when they ask for something (`submit`, `insert`, `note`, `action`).
   - **New action kinds:** `mode`, `patch`, `refresh` and `open`.
   - **Ordering:** both clients finish a settings change before the next command starts, so "mode, then the plan" can't race.
7. **Memory is the `memory` plugin**, a `service-plugin` that provides `memory@1`, `prompt-section@1` and `tool@1`.
   - **Tools:** `memory.save`, `memory.read` and `memory.forget`.
   - **Prompt:** an optional, capped section with both indexes and when to save.
   - **`/memory`:** shows the indexes via `memory@1 list`.
   - **Scopes:** `user` and `project`; project memories are keyed by the workspace's host path.
   - **Storage:** files in the plugin's own folder (`$PDH_HOME/data/pdh.memory`), never in the workspace. Writes log `memory.saved` and `memory.forgot`.
8. **Skills** are read from the profile's `dirs`, then `~/.claude/skills`, `~/.agents/skills`, `<workspace>/.claude/skills` and `<workspace>/.agents/skills`.
   - **Override order:** later folders win by name. `standard_dirs = false` turns this off.
   - **Symlinks:** a skill folder that is a symlink out of every mounted folder is mounted on its own, since WASI mounts don't follow links out.
   - **`load_skill`** lists a skill's other files and where it lives (so scripts can run) and reads one with `file`, never outside the skill.
9. **Clients:**
   - **GUI:** a mode chip in the header (Shift-Tab cycles ask → auto → plan), and a patches chip that toggles patches and refreshes.
   - **TUI:** the status bar shows `[mode]`.
   - **Both:** `commands-core` adds `/mode`, `/patch`, `/refresh`, `/plan [task]` and `/memory`.

## Consequences
- **No kernel or WIT change.** The protocol gains `session.settings` and `session.configure` (additive; `PROTOCOL_VERSION` stays 1). `turn.submit` is unchanged.
- **Changes wait for the turn.** A mode change mid-turn is refused ("between turns") because reloading the policy could abort a running call.
- **The mock profiles have no plan or memory plugin**, so the eval baseline is unchanged.
- **Not done:**
  - changing settings while a turn runs;
  - per-step plan checklists;
  - plan diffs between versions;
  - a memory browser view;
  - skills from installed packages.

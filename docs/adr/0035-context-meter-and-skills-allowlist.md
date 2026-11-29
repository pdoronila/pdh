# 0035: Context meter, plan limits and a skills allowlist

Status: accepted (2026-11-29; proposed 2026-11-28). See **As built** at the end. Builds on ADR 0031 (token burn: `pdh log stats --tokens`, compaction limits), 0034 (GUI layout: prompt area, side panel), 0024 (Settings), 0011 (`claude-plan`).

## Context
- **What goes into a call is invisible.** The numbers exist, scattered across the log:
  - `context.injected` gives each prompt section and its tokens.
  - `model.request` carries the tool specs.
  - `model.response` and `model.cost` give the input size.
  - The compactor's limit comes from ADR 0031.
  
  In a recent real session PDH's prompt was about 5,400 tokens per call: project rules 2,693, the skills index 2,005, agent instructions 208, the code-mode hint 196, memory 148, the rest about 200.
- **`claude -p` adds little.** A capture of the request it sends (2026-11-28, Claude Code 2.1.330, PDH's flags, a local listener answering 400 so no tokens were used) shows:
  - **No duplication.** It sends 0 tools, no skill list, no MCP servers and no CLAUDE.md.
  - **About 1.7 KB of its own around PDH's system prompt:**
    - a billing header line;
    - "You are a Claude agent, built on Anthropic's Claude Agent SDK.";
    - a reminder with the account email (~630 chars);
    - an `# Environment` block (~1 KB) naming the temp working directory and "Is a git repository: false".
  - **Flags change what the CLI loads, not what it sends.** `--safe-mode`, `--disable-slash-commands` and `--exclude-dynamic-system-prompt-sections` produced the same request. `--bare` would strip more, but it refuses OAuth, so it can't use the plan.
- **The skills index is mostly not PDH's.** It is built from `~/.claude/skills`, `~/.agents/skills` and the repo's `skills/`, de-duplicated by name. That is about 40 skills, most of them for the user's own Claude Code work (writing-*, scaffold-exercises, migrate-to-shoehorn, ...). Every PDH call pays for their descriptions (about 2,000 tokens, mostly cached).
- **Plan limits are only noticed when hit.** model-claude-sdk reads `rate_limit_event` from `claude -p` only to turn a `rejected` status into a 429. Nothing shows how much of the 5-hour or weekly allowance is used.

## Decisions
1. **A context plugin, `plugins/context` (ui-plugin, WASM, `log` capability).** It folds the session's events into what the next request carries:
   - **The parts:** system prompt by section (`context.injected` with `kind: prompt_section`), tool specs (bytes and tokens from the last `model.request`'s `tools`), loaded skills (`context.injected kind: skill`), conversation messages (the last `model.response`'s input tokens minus the rest), and what trimming and compaction removed (`context.trimmed`, `context.compacted`).
   - **The limits:** the model's window (catalog) and the compactor's trigger (`min(threshold × window, max_context_tokens)`).
   - **The last call:** input, cached and uncached tokens.
   - **The `claude -p` wrapper**, estimated at about 450 tokens and labelled as such, for claude-plan sessions.
   
   It renders a `context` view for the side panel: a stacked bar, a table of parts with tokens and share, the limit lines, and the plan limits (decision 3). After each change it emits `context.usage {used, limit, window, parts: [{name, tokens}]}` for the prompt bar.
2. **A context ring in the prompt area.** An outlined circle beside the model picker, filled clockwise by `used / limit`, as in Claude Desktop. It is neutral below 70%, amber to 90%, and red above. Its tooltip reads "52k of 160k · compacts at 160k". Clicking it opens the side panel on the Context tab. pdh-client folds `context.usage` into the session's state (like the model label), so the ring draws with no view; a session without the plugin shows no ring.
3. **Plan limits from `claude -p`.** model-claude-sdk emits `model.plan_limits {limits: [{type, status, utilization?, resets_at}]}` from every `rate_limit_event`, whatever its status. `type` is `five_hour` or `seven_day` (a weekly Opus limit if the CLI reports one). The context view shows each as a bar with the reset time, and the ring's popover repeats them for claude-plan sessions. Phase 0 first records which fields the CLI actually sends and when. If utilization only arrives near a limit, the view says "under N%" until then. If it is never sent, the view shows status and reset only, and the gap goes to the open questions; there is no polling of undocumented endpoints.
4. **A skills allowlist in Settings.** Settings → Skills lists every skill PDH can find, by folder, with its description size in tokens and a toggle.
   - Built-in skills (`skills/` in the repo, such as `pdh-plugin-authoring` and `pdh-self-hosting`) are on by default.
   - Skills from `~/.claude/skills`, `~/.agents/skills` and a workspace's `.claude/skills`/`.agents/skills` are **off unless ticked**.
   - The choice is stored as `skills = { allow = [names] }` in settings.toml, and `skills::dirs`/the skills plugin's config apply it.
   - `load_skill` still loads any skill by name on request, so nothing becomes unreachable; only the index shrinks.
   - The header of the list shows the index's total tokens before and after.
   - Changing the allowlist also changes what new sessions list: existing sessions pick it up on `/refresh`.
5. **The workspace path stays out of the prompt for now** (see "Workspace path" below). Decide after phase 2 shows how much the Environment block matters in practice.

## Workspace path: options
`claude` runs in an empty temp folder so it picks up no project CLAUDE.md, which PDH already sends as `project-rules`. The cost is a misleading Environment block: a temp working directory, "not a git repository". Non-Claude providers get no environment at all. The options:

| | Today: temp folder, no path | A: PDH's prompt names the workspace | B: `claude` runs in the workspace, `--setting-sources ""` |
| --- | --- | --- | --- |
| What the model is told | temp folder, not git (claude-plan); nothing (others) | the real path, plus the misleading block for claude-plan | the real path and "git: true" from Claude Code itself; nothing for others |
| CLAUDE.md doubled | no | no | no: tested, `--setting-sources ""` leaves it out (with `project` it adds 11 KB) |
| Other leaks | none | none | Claude Code's **auto-memory index for that folder** (`~/.claude/projects/<path>/memory/MEMORY.md`, 605 chars here) comes in: your Claude Code notes, not PDH's |
| Cache | one prefix for all workspaces | the prefix differs per workspace and worktree | the prefix differs per workspace |
| Absolute paths | the model learns them from tool output | it can write them up front; PDH's fs tools take workspace-relative paths and localise absolute ones inside the workspace, but an absolute path outside is refused | same as A, for claude-plan only |
| Effort | none | one line in prompt-base (from `session-info`) | the cwd change in model-claude-sdk, plus a test that no CLAUDE.md comes in |

Pros of naming the path (A): one honest answer for every provider; `git`, `cargo` and shell commands with absolute paths work first time; subagents in worktrees know which tree they are in. Cons: it contradicts the temp-folder block on claude-plan (two statements, one wrong), the prompt prefix stops being shared across workspaces, and it nudges the model toward absolute paths where the tools want relative ones. B fixes the contradiction for claude-plan, but brings in Claude Code's memory for that folder and needs a test that `claude` never starts reading project settings. A reasonable path: A alone if the misleading block shows up as real confusion in sessions (the context view will show the wrapper); A + B only if we accept or strip the memory index.

## Phases
0. **Probe.** Record a real `claude -p` stream's `rate_limit_event`s over a few turns in a temp PDH_HOME with a fixture (`fake_claude` replays the shape in tests from then on). Write down the fields and when they arrive. *Done when:* the ADR names the fields, and `fake_claude --fake-limits` emits them.
   **Done.** I recorded a real stream on 2026-11-29: Claude Code 2.1.330, PDH's flags, Haiku 5.5, two turns in one process. The first turn printed one `rate_limit_event`, before its `result`; the second printed none. So it comes once per process, or when something changes, not on every turn. Its shape:
   ```json
   {"type": "rate_limit_event", "rate_limit_info": {
     "status": "allowed_warning", "resetsAt": 1796248800, "rateLimitType": "seven_day",
     "utilization": 0.93, "overageStatus": "rejected", "overageDisabledReason": "org_level_disabled",
     "isUsingOverage": false, "surpassedThreshold": 0.75, "overageEnabled": false,
     "unifiedWindows": {
       "five_hour": {"utilization": 0.37, "resetsAt": 1795953600, "status": "allowed"},
       "seven_day": {"utilization": 0.93, "resetsAt": 1796248800, "status": "allowed_warning", "surpassedThreshold": 0.75}}}}
   ```
   - Utilization (0–1) comes for **both** windows on every event, far from any limit too, so decision 3's "under N%" fallback isn't needed.
   - The top-level fields describe the window closest to its limit.
   - `resetsAt` is Unix seconds.
   - `status` is `allowed`, `allowed_warning` (past `surpassedThreshold`) or `rejected`.

   Since it doesn't come every turn, the context view keeps the last one and its time. `fake_claude --fake-limits` prints the same shape, with the five-hour window at 10% × turn.
1. **Plan limits event.** model-claude-sdk emits `model.plan_limits` from every `rate_limit_event`; `pdh log stats --tokens` lists the last ones. *Done when:* a pool test sees the event with type, status, utilization (when sent) and reset.
   **Done.** model-claude-sdk emits `model.plan_limits {limits: [{type, status, utilization, resets_at, surpassed_threshold}], status, using_overage}` (`plan_limits`). There is one entry per `unifiedWindows` window, or the event's single window in older shapes. `pdh log stats --tokens` prints the newest, e.g. "plan limits (2026-11-29 10:00): five_hour 37% (allowed), seven_day 93% (allowed_warning)". Tested by the unit test, `pool::plan_limits_are_emitted` (two turns through `fake_claude --fake-limits`) and the tokenstats test.
2. **Context plugin.** `plugins/context`, its fold (unit tests over recorded events: sections, tools, skills, messages, trims, compactions, limits, the claude-plan wrapper), the `context` view and `context.usage`. Mounted in `coding` and `mock-coding`. *Done when:* the fold tests pass, a daemon test on the mock profile sees `context.usage` after a turn with parts that add up to the model's input tokens (within the wrapper estimate), and the view lists them.
   **Done, without `context.usage`.** A UI plugin is replayed the session's history whenever it mounts, so an event it emitted from `on_event` would be logged again on every resume. The meter is a view instead. `plugins/context` (`pdh.ui.context`) renders two views:
   - **`context`** (region `right`): the last request's size against the limit, cached share, the compaction and trim points, the window and the model. A table of parts (system prompt, tool definitions, conversation, and the `claude -p` wrapper estimate on claude-plan) that add up to the last input. The system-prompt sections, skills loaded, what trimming and compaction removed, and the Claude plan's windows as gauges.
   - **`meter`** (a new region `prompt`): one `gauge {value, max, tone, label, detail}`, the new view node, which clients draw as a bar until the ring in phase 3.

   The compactor logs `context.limit {limit, window, trim_at, model, provider}` when those numbers change, since the plugin can't read the compactor's config. Side calls (compaction, extraction) don't count as the last request. The plugin is mounted in `coding` and `mock-coding` and is in `just test`. Tested by the fold's unit tests (parts add up; a new section set replaces the old; drops; trims and compactions; the gauge's tone and text; no wrapper off claude-plan), `view::tests::gauges_round_trip_and_parse_leniently`, and `context::the_context_views_show_what_the_request_carried` (a mock-coding turn: the meter's value is the last input and its max the logged limit; the context view lists the parts; one `context.limit` while it stays the same). The mock eval suite is unchanged (gate passed).
3. **Context ring.** pdh-client folds `context.usage` and `model.plan_limits`; the GUI draws the ring in the prompt area, with its tooltip, colours and a click that opens the Context tab; the TUI shows "ctx 52k/160k" in its status line. *Done when:* GUI tests check the fill at 0%, 50% and 95% (colour), the tooltip text and that a click opens the Context tab; a TUI test checks the status text.
   **Done, from the `meter` view.** The GUI's prompt controls draw the first `prompt`-region gauge (`Root::context_gauge`, `RingState`) as an 18px ring left of the model chip:
   - The outline is drawn first, then an arc from 12 o'clock clockwise over `value / max` (`panels::ring`, a GPUI canvas with stroked paths).
   - The arc is dim while `ok`, amber for `warn` (70%+) and red for `error` (90%+).
   - Its tooltip is "Context 32%" over the meter's detail, e.g. "52k of 160k · compacts at 160k · 5-hour 37% · weekly 93%". That puts the plan windows in the tooltip on claude-plan.
   - A click opens the same plugin's `right` view (the Context tab) in the side panel.
   - No meter, or one with `max` 0, shows no ring.

   The TUI's status line shows "[ctx 52k/160k]", grey, yellow or red by tone. Tested by the GUI test `the_context_ring_fills_and_opens_the_context_tab` (0%, 50% and 95% fills and tones, the tooltip text, the ring inside the prompt controls left of the model chip, the click opening `pdh.ui.context/context`) and the TUI test `the_status_line_shows_the_context_meter`.
4. **Skills allowlist.** settings.toml `skills.allow`, `settings.general {skills_allow}`, Settings → Skills (folders, toggles, token totals), the skills plugin honouring it, built-ins always listed, `load_skill` unchanged. *Done when:* unit tests for the filter and the settings round trip, a GUI test toggling a skill, and a daemon test where an unticked home skill is missing from the index but still loads by name.
   **Done.** Parts of the change:
   - **The skills plugin's index (`listed`)** keeps skills from the first `builtin_mounts` mounts, which are the profile's own folders and their linked skills, plus those named in `allow`. `load_skill` and `skill@1` still reach every skill. Without `builtin_mounts` (a profile that mounts the plugin itself) nothing changes.
   - **`skills::config_with`** sets `builtin_mounts` to the number of mounts before the first standard folder.
   - **settings.toml `[skills] allow = [...]`**: `settings::skills_allow` adds it to the skills slot's `allow` when the daemon composes a session's profile, not in `--safe`. It sits there rather than in session start so in-process runs and tests never read your settings.
   - **`settings.general {skills: {name: bool}}`** ticks and unticks.
   - **`settings.get` → `skills {skills: [{name, description, folder, builtin, on, tokens}], listed_tokens, all_tokens}`**, built by `skills::found`.
   - **Settings → Skills** (a section after Plugins) lists each skill with where it lives, its cost and a toggle. PDH's own skills can't be unticked. The line above the list reads "about N tokens per request now · M with every skill listed".

   On this machine that is 44 skills: about 2,020 tokens with every one listed (the real session measured 2,005), and 153 with PDH's 2. Tested by the plugin's `listed` test, `skills::tests::found_lists_builtin_then_home_skills_with_their_cost`, `settings::tests::skills_allow_reaches_the_skills_slot`, the settings round trip, the GUI test `the_skills_section_ticks_skills_into_the_index`, and `skills_allow::skills_outside_the_profile_are_listed_only_when_allowed` (an unallowed workspace skill is out of the prompt and loads by name; allowed, it is listed). `prompt::workspace_agent_skills_folders_are_read_too` now allows its skill.
5. **Wrap-up.** Status accepted with an "As built" section, CLAUDE.md line, the plugin-authoring skill if view nodes or tools changed, and before/after numbers: the skills index tokens and the prompt total on a real session.
   **Done.** As built below; the CLAUDE.md line; the plugin-authoring skill documents `gauge` and the `prompt` region (`cargo pdh gen-skill`). The numbers are from this machine's folders and a real session's `context.injected` events. No session has run on this build yet.

## Open questions
- Should the allowlist be per profile or per agent (a self-improve agent wants different skills from a docs agent)?
- Workspace path: A, B, both, or neither, after the context view has shown the wrapper's share in real sessions.
- Should the ring count the `claude -p` wrapper exactly (by asking the CLI) rather than estimating it?

## As built
All six phases are done; each phase's note above says what was built and how it was tested. Departures from the decisions:
- **The meter is a view, not a `context.usage` event** (decision 1). A UI plugin is replayed the session's history whenever it mounts, so its emits would be logged again on every resume. The context plugin renders a `meter` view in a new `prompt` region, with one new view node, `gauge`, and the GUI draws that as the ring.
- **The compactor logs `context.limit`** when its numbers change, because the context plugin can't read the compactor's config.
- **Plan windows come as utilization on every `rate_limit_event`** (phase 0), for both windows, far from any limit too. The event comes once per `claude` process, though, so the view shows when it was last reported.
- **The skills allowlist is applied when the daemon composes a session** (the skills slot's `allow`), not when the plugin mounts. That keeps in-process runs and tests clear of your settings.toml.

Numbers on this machine, 2026-11-29:

| | before | after |
| --- | --- | --- |
| skills listed in the prompt | 44 | 2 (PDH's own) + whatever you tick |
| skills index, tokens per request | 2,005 (a real session), ~2,020 (all 44 estimated) | 153 |
| PDH's prompt, tokens per request | 5,444 | about 3,600 (the same sections, skills at 153) |
| plan usage seen | only at a refusal | 5-hour 37%, weekly 93% at the probe, on every `claude -p` process |

The workspace path is still open (decision 5): the Context tab now shows how big the `claude -p` wrapper is next to everything else.


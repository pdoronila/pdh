# PDH

Rust agent harness. Tiny kernel; everything else is a hot-reloadable plugin.
Read docs/design.md before changing architecture. Decisions live in docs/adr/.

## Status
- The build phases 0-10 are done; their decisions are in docs/adr/, the original phase prompts in git history (`git show 6e80457:CLAUDE.md`).
- PDH is developed by itself, through the self-hosting loop (skill pdh-self-hosting).
- What's next lives in ROADMAP.md (the software factory). Its first two phases are built:
  factory checks and review (ADR 0026) and pipelines (ADR 0027).

## Rules
- The kernel (crates/pdh-kernel) knows nothing about models, tools, sessions or UI.
  Kernel budget: 5,000 lines excluding tests. New kernel features need an ADR.
- Every side effect a plugin performs goes through Context and is recorded in its Scope.
- Every bus event is written to the log before dispatch. Never bypass the bus.
- No unwrap/expect outside tests and main. Errors use thiserror in libraries, anyhow in binaries.
- Platform: macOS (Apple silicon) first. Keep Linux compiling in CI; no Windows work yet.
- Async runtime: tokio. Logging: tracing. Serialization: serde_json.
- Tests: cargo nextest. Property tests (proptest) for scope disposal and remount ordering.
- First-party plugins target WASI 0.3 (wasip3 bindings, component-model async).

## Commands
- cargo check --workspace
- cargo nextest run --workspace
- cargo clippy --workspace -- -D warnings
- just plugins   # build all wasm plugins into ./plugins-dist
- just dev       # run daemon with the dev profile
- pdh daemon [stop|status]   # clients start it on demand; state in $PDH_HOME/run
- pdh tui                    # the TUI (cargo build -p pdh-tui first)
- pdh gui                    # native client (macOS; cargo build -p pdh-gui first)
- GUI layout (ADR 0034): header ☰, spend chip (`spend.summary`: today, 5 days, 4 weeks, 4 months from model.cost; every call at API rates, Claude plan included, re-priced from the catalog if logged without; "n unpriced" when no price is known), + New; one right side panel with tabs Tasks · Pipelines · Terminal (Cmd-J) · right views (◧, Cmd-Alt-B); session tabs Chat, Trajectory, Plan (only with a plan); agent/mode/codemax/code-mode/model under the composer; footer ⚙ Settings, status (click: last 8), daemon light; no patch pickers (agents pick patches)
- composer commands and @file completion are command-plugin WASM plugins (plugins/commands-core, ADR 0014); UI views pick a region in [ui.views.<id>] (right|bottom|status|main; main = a tab beside Chat, e.g. plugins/trajectory, ADR 0017)
- pdh run --patch profiles/patches/sandbox-apple.toml ...   # layered profile patches (also $PDH_HOME/profile.patch.toml)
- cargo pdh new-plugin <name> --world <tool|model|policy|loop|ui|prompt|command|service>-plugin   # templates in crates/pdh-templates
- cargo pdh gen-skill [--check]   # regenerate skills/pdh-plugin-authoring/SKILL.md (CI fails on drift)
- pdh --safe <command>            # built-in plugins only (no self-created or user plugins)
- pdh run --profile coding --patch profiles/patches/creator.toml ...   # Creator mode (plugin_scaffold/build/trial/promote; promotes always need a human)
- session settings mid-session (ADR 0018): mode ask|auto|plan (GUI Shift-Tab, /mode; auto also continues past max_steps without asking, ask/plan ask), /patch <name>, /refresh; /plan [task] = plan mode (read-only, plan.submit → Plan tab → Approve/Edit/Send back); /memory; skills also from ~/.agents/skills, ~/.claude/skills and the workspace's .agents/skills, .claude/skills
- while a turn runs (ADR 0021): Enter steers into it, Cmd-Enter (TUI Ctrl-L) queues for the next; turn.submit `when: steer|queue`, turn.unqueue
- task list (ADR 0022, native `tasks` in coding): subagent work pending → done → merged in $PDH_HOME/tasks; GUI header "Tasks n" → Merge / Discard / Ask agent to rebase; task.add/done/list (task.merge/discard guarded); eval-gated repos run the gate before merging
- todos (ADR 0032): agents file work for later with task.propose {title, context, category: regression|finding|follow_up|idea, prompt?, repo?} (3 a turn, duplicates merge, denied ones answer "denied before"); the Tasks panel's Todos section: Start (new session in the todo's repo) / Plan (plan mode) / Edit / Deny (reason) / Delete / Done; task.list {todos: true}; events task.proposed, task.triaged; eval todo-propose-calc
- software factory (ADR 0026, ROADMAP.md): patch `factory` (Settings → Plugins, or /patch factory); a repo's .pdh/project.toml ([checks] build/test/lint, [review]) gates task merges: checks in the worktree → eval gate → reviewer session (agents/factory/reviewer.toml, verdict JSON); Check runs them without merging; self.eval runs the same review (a block refuses self.merge/self.upgrade); sessions@1 (start notify:false, wait) for plugins
- pipelines (ADR 0027, factory patch): pipelines/*.toml ($PDH_HOME/pipelines, <repo>/.pdh/pipelines) or inline; stages agent|implement|check|review|gate|merge|pipeline with templates, when, on_fail loops, for_each fan-out; pipeline.run/status/cancel/retry/list (Retry goes on from the failed stage, in its own session), /pipeline <name> <input>, Pipelines tab; state in pipeline.* log events (resumes after a restart); a stage whose session paused at max_steps (unattended continue ask timed out) shows ⏸ and waits for your "Continue?" (a `later` loop.continue approval in that session; sessions@1.wait `paused`, `wait {paused}`; yes continues the same session, no fails it incomplete); runs show beside Tasks (one header panel, tabs Tasks | Pipelines); stage sessions nest under the session running the pipeline; the header mode (ask/auto) is for every session (settings.toml default_mode; idle sessions switch, busy ones after their turn; plan stays per session)
- main session (ADR 0023): sidebar ◆ Main (TUI /main) opens one session per home (profile `main`, Opus 5.5, workspace $PDH_HOME/main) that hands work to sessions with sessions.list/start/send/read and gets their answers back as turns; sidebar sections Sessions and Agents (what each is doing; SessionInfo.doing)
- Settings (ADR 0024): GUI ⚙ / Cmd-, (TUI /settings summary): agent CLIs (installed, logged in, Log in runs `claude auth login` / `codex login` in a terminal tab), provider keys to the keychain with Test (lists models; OpenRouter, Command Code, Bedrock, Anthropic), plugins and patches on/off, budgets, default profile; stored in $PDH_HOME/settings.toml (a layer after profile.patch.toml); Local model card (OpenAI-compatible server: address, model, context window, optional LOCAL_API_KEY) adds a `local` provider to new sessions
- codemax (ADR 0025): a per-session switch (New session dialog checkbox, header chip, TUI /codemax, pdh run --codemax): starts in plan mode on the plan model, implements on the implement model after approval; models, defaults and the ticked model list (what pickers show) live in Settings → Models; `--profile codemaxing` = coding + codemax
- codemax handback (ADR 0029): the codemax-guard plugin (slot codemax_guard, mounted by settings::codemax) watches the implement model; on friction (repeat, churn, same_failure, error_streak, budget, codemax.escalate) the plan model takes the turn mid-turn and may codemax.delegate back; after an implemented turn that changed files a review turn on the review model queues itself (approve | changes → fix turn, up to review_rounds | block); stages, limits and [codemax.friction] in Settings → Models → Codemax; handbacks per implement model: `pdh codemax stats [--since <date>]`; eval tasks `codemax-*` ([task.codemax])
- code mode (ADR 0030): code.run {script} runs a short JS script in plugins/code-mode whose tools.* calls go through tool-registry (policy, hooks, lifecycle, nested by cause/parent); a per-session switch like codemax (Settings.code_mode in settings.rs mounts profiles/patches/code-mode.toml, allows code.run first in policy, sets prompt-base code_mode), off by default: Settings → General (code_mode for new sessions), the header chip, /codemode, `pdh run --code-mode`; codemax-guard counts one code.run as one error_streak entry
- session loading and archive (ADR 0036): resume hydrates only the topics a reader keeps; GUI/TUI attach `compact: true` (chunk runs and a call's output merged, latest view tree only; same transcript), the backlog waits for room instead of lagging; the chat draws the newest 80 steps (Show earlier); `sessions/<id>/archived` hides a session from session.list and refuses attach (code ARCHIVED; log.read still reads it): session.archive/unarchive/archived {query}, GUI sidebar ⊟ and ⊟ Archive (Open read-only, Restore), TUI /archive, /archived [q], /unarchive <n|id>; Settings → General → Archive `archive_after_days` (14, 0 never; by last message or turn end, never running/waiting/main); timings: `cargo run -p pdh-client --example open_timing` against a PDH_HOME copy
- profiles: `coding` (daily driver), `minimal` (no Claude); the scripted-model `mock`/`mock-coding` live in profiles/test (hidden from the picker; `--profile mock` still works)
- pdh run --profile mock --workspace fixtures/sample-repo --yes "Fix the failing test"   # agent without an API key (via the daemon; --in-process for no daemon)
- pdh log tree|stats|search|export last ; pdh replay last --swap model=<profile.toml>
- token burn (ADR 0031): `pdh log stats [<session> | --all] --tokens [--since <date>] [--tree] [--json]` (by provider/model/agent/purpose, context spread, tool-result bytes, cache misses, claude -p restarts); eval fixtures tokens-calc, tokens-calc-long (`follow_ups` = more turns); fs.read {path, offset?, limit?} (2,000 lines / 64 KB), shell.exec output capped (max_output_bytes 16 KB, head + tail); compactor compacts at min(threshold × window, max_context_tokens 160k, per model in Settings → Models) and first trims old tool results to stubs (`context.trimmed`; trim_at 100k or ¾ of the limit); code mode: reading tools are script-only (registry `script_only`), one nudge after 3 single reads; tool lists take `!glob` (coding drops terminal.* and ui.*); prompt budget 12k, project rules priority 85 and cut at 8k tokens
- context meter (ADR 0035): plugins/context (`pdh.ui.context`) folds prompt sections, tool specs, the last input, trims/compactions, the compactor's `context.limit` and `model.plan_limits` (claude -p's 5-hour and weekly windows) into a side-panel Context tab and a `prompt`-region `gauge`, drawn as the ring left of the model chip (click → Context tab; TUI "[ctx 52k/160k]"); Settings → Skills (settings.toml `[skills] allow`): the skills index lists PDH's own skills plus ticked ones, load_skill still loads any by name
- profile `coding`: Claude on your plan by default (claude-plan via `claude -p`; Command Code fallback), edit/search/cargo/git tools, web.search (provider plugins `web-search-tavily`/`-exa`/`-firecrawl` as `web-search-provider@1`, ADR 0028)+web.fetch/web.fetch_range (cached, token-budgeted, optional `prompt` extract mode; page readers `web-fetch-jina`/`-firecrawl` as `web-fetcher@1`, no key in web-fetch; SSRF guard `net_public_only`; the same entries as the standalone patch `profiles/patches/web.toml`, which `coding` cannot include), agent.run subagents (worktrees), compaction
- pdh run --profile coding --patch profiles/patches/rust-hooks.toml ...   # cargo check fed back after Rust edits (also mcp-github.toml)
- pdh auth add <provider> ; pdh auth list   # keys in the OS keychain (profiles name env vars; never put keys in files)
- pdh models [--refresh]                    # the model catalog (context, tools, prices) for a profile's providers
- pdh run --profile coding --agent <name> ...   # router + providers + agents: built in `default` and `self-improve` (agents/), yours in $PDH_HOME/agents or <workspace>/agents, listed after; TUI /agent, /model
- pdh eval run [--agent <name>] [--dist <plugins-dist>] [--task <glob>]   # eval suite (evals/), gated on evals/baseline.json; --record-golden then --update-baseline after an intended change (own commit)
- pdh run --profile coding --agent self-improve ...   # self-hosting (the agent brings the selfhost patch; agents name patches with `patches = [...]`): agent.run worktree → self.check → self.eval → self.merge/self.upgrade (human approves); skill pdh-self-hosting
- pdh upgrade --from <worktree> ; pdh daemon info   # build, test, gate, hand the daemon over (sessions resume; ADR 0013)

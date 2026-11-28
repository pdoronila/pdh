### CLAUDE.md seed

```markdown
# PDH

Rust agent harness. Tiny kernel; everything else is a hot-reloadable plugin.
Read docs/design.md before changing architecture. Decisions live in docs/adr/.

## Current phase
Phase 10: self-hosting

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
- GUI layout (ADR 0034): header ☰, spend chip (`spend.summary`: today, 5 days, 4 weeks, 4 months from model.cost), + New; one right side panel with tabs Tasks · Pipelines · Terminal (Cmd-J) · right views (◧, Cmd-Alt-B); session tabs Chat, Trajectory, Plan (only with a plan); agent/mode/codemax/code-mode/model under the composer; footer ⚙ Settings, status (click: last 8), daemon light; no patch pickers (agents pick patches)
- composer commands and @file completion are command-plugin WASM plugins (plugins/commands-core, ADR 0014); UI views pick a region in [ui.views.<id>] (right|bottom|status|main; main = a tab beside Chat, e.g. plugins/trajectory, ADR 0017)
- pdh run --patch profiles/patches/sandbox-apple.toml ...   # layered profile patches (also $PDH_HOME/profile.patch.toml)
- cargo pdh new-plugin <name> --world <tool|model|policy|loop|ui|prompt|command|service>-plugin   # templates in crates/pdh-templates
- cargo pdh gen-skill [--check]   # regenerate skills/pdh-plugin-authoring/SKILL.md (CI fails on drift)
- pdh --safe <command>            # built-in plugins only (no self-created or user plugins)
- pdh run --profile coding --patch profiles/patches/creator.toml ...   # Creator mode (plugin_scaffold/build/trial/promote; promotes always need a human)
- session settings mid-session (ADR 0018): mode ask|auto|plan (GUI Shift-Tab, /mode), /patch <name>, /refresh; /plan [task] = plan mode (read-only, plan.submit → Plan tab → Approve/Edit/Send back); /memory; skills also from ~/.agents/skills, ~/.claude/skills and the workspace's .agents/skills, .claude/skills
- while a turn runs (ADR 0021): Enter steers into it, Cmd-Enter (TUI Ctrl-L) queues for the next; turn.submit `when: steer|queue`, turn.unqueue
- task list (ADR 0022, native `tasks` in coding): subagent work pending → done → merged in $PDH_HOME/tasks; GUI header "Tasks n" → Merge / Discard / Ask agent to rebase; task.add/done/list (task.merge/discard guarded); eval-gated repos run the gate before merging
- todos (ADR 0032): agents file work for later with task.propose {title, context, category: regression|finding|follow_up|idea, prompt?, repo?} (3 a turn, duplicates merge, denied ones answer "denied before"); the Tasks panel's Todos section: Start (new session in the todo's repo) / Plan (plan mode) / Edit / Deny (reason) / Delete / Done; task.list {todos: true}; events task.proposed, task.triaged; eval todo-propose-calc
- software factory (ADR 0026, ROADMAP.md): patch `factory` (Settings → Plugins, or /patch factory); a repo's .pdh/project.toml ([checks] build/test/lint, [review]) gates task merges: checks in the worktree → eval gate → reviewer session (agents/factory/reviewer.toml, verdict JSON); Check runs them without merging; self.eval runs the same review (a block refuses self.merge/self.upgrade); sessions@1 (start notify:false, wait) for plugins
- pipelines (ADR 0027, factory patch): pipelines/*.toml ($PDH_HOME/pipelines, <repo>/.pdh/pipelines) or inline; stages agent|implement|check|review|gate|merge|pipeline with templates, when, on_fail loops, for_each fan-out; pipeline.run/status/cancel/retry/list (Retry goes on from the failed stage, in its own session), /pipeline <name> <input>, Pipelines tab; state in pipeline.* log events (resumes after a restart); runs show beside Tasks (one header panel, tabs Tasks | Pipelines); stage sessions nest under the session running the pipeline; the header mode (ask/auto) is for every session (settings.toml default_mode; idle sessions switch, busy ones after their turn; plan stays per session)
- main session (ADR 0023): sidebar ◆ Main (TUI /main) opens one session per home (profile `main`, Opus 5.5, workspace $PDH_HOME/main) that hands work to sessions with sessions.list/start/send/read and gets their answers back as turns; sidebar sections Sessions and Agents (what each is doing; SessionInfo.doing)
- Settings (ADR 0024): GUI ⚙ / Cmd-, (TUI /settings summary): agent CLIs (installed, logged in, Log in runs `claude auth login` / `codex login` in a terminal tab), provider keys to the keychain with Test (lists models; OpenRouter, Command Code, Bedrock, Anthropic), plugins and patches on/off, budgets, default profile; stored in $PDH_HOME/settings.toml (a layer after profile.patch.toml); Local model card (OpenAI-compatible server: address, model, context window, optional LOCAL_API_KEY) adds a `local` provider to new sessions
- codemax (ADR 0025): a per-session switch (New session dialog checkbox, header chip, TUI /codemax, pdh run --codemax): starts in plan mode on the plan model, implements on the implement model after approval; models, defaults and the ticked model list (what pickers show) live in Settings → Models; `--profile codemaxing` = coding + codemax
- codemax handback (ADR 0029): the codemax-guard plugin (slot codemax_guard, mounted by settings::codemax) watches the implement model; on friction (repeat, churn, same_failure, error_streak, budget, codemax.escalate) the plan model takes the turn mid-turn and may codemax.delegate back; after an implemented turn that changed files a review turn on the review model queues itself (approve | changes → fix turn, up to review_rounds | block); stages, limits and [codemax.friction] in Settings → Models → Codemax; handbacks per implement model: `pdh codemax stats [--since <date>]`; eval tasks `codemax-*` ([task.codemax])
- code mode (ADR 0030): code.run {script} runs a short JS script in plugins/code-mode whose tools.* calls go through tool-registry (policy, hooks, lifecycle, nested by cause/parent); a per-session switch like codemax (Settings.code_mode in settings.rs mounts profiles/patches/code-mode.toml, allows code.run first in policy, sets prompt-base code_mode), off by default: Settings → General (code_mode for new sessions), the header chip, /codemode, `pdh run --code-mode`; codemax-guard counts one code.run as one error_streak entry
- profiles: `coding` (daily driver), `minimal` (no Claude); the scripted-model `mock`/`mock-coding` live in profiles/test (hidden from the picker; `--profile mock` still works)
- pdh run --profile mock --workspace fixtures/sample-repo --yes "Fix the failing test"   # agent without an API key (via the daemon; --in-process for no daemon)
- pdh log tree|stats|search|export last ; pdh replay last --swap model=<profile.toml>
- token burn (ADR 0031): `pdh log stats [<session> | --all] --tokens [--since <date>] [--tree] [--json]` (by provider/model/agent/purpose, context spread, tool-result bytes, cache misses, claude -p restarts); eval fixtures tokens-calc, tokens-calc-long (`follow_ups` = more turns); fs.read {path, offset?, limit?} (2,000 lines / 64 KB), shell.exec output capped (max_output_bytes 16 KB, head + tail); compactor compacts at min(threshold × window, max_context_tokens 160k, per model in Settings → Models) and first trims old tool results to stubs (`context.trimmed`; trim_at 100k or ¾ of the limit); code mode: reading tools are script-only (registry `script_only`), one nudge after 3 single reads; tool lists take `!glob` (coding drops terminal.* and ui.*); prompt budget 12k, project rules priority 85 and cut at 8k tokens
- profile `coding`: Claude on your plan by default (claude-plan via `claude -p`; Command Code fallback), edit/search/cargo/git tools, web.search (provider plugins `web-search-tavily`/`-exa`/`-firecrawl` as `web-search-provider@1`, ADR 0028)+web.fetch/web.fetch_range (cached, token-budgeted, optional `prompt` extract mode; page readers `web-fetch-jina`/`-firecrawl` as `web-fetcher@1`, no key in web-fetch; SSRF guard `net_public_only`; the same entries as the standalone patch `profiles/patches/web.toml`, which `coding` cannot include), agent.run subagents (worktrees), compaction
- pdh run --profile coding --patch profiles/patches/rust-hooks.toml ...   # cargo check fed back after Rust edits (also mcp-github.toml)
- pdh auth add <provider> ; pdh auth list   # keys in the OS keychain (profiles name env vars; never put keys in files)
- pdh models [--refresh]                    # the model catalog (context, tools, prices) for a profile's providers
- pdh run --profile coding --agent <name> ...   # router + providers + agents: built in `default` and `self-improve` (agents/), yours in $PDH_HOME/agents or <workspace>/agents, listed after; TUI /agent, /model
- pdh eval run [--agent <name>] [--dist <plugins-dist>] [--task <glob>]   # eval suite (evals/), gated on evals/baseline.json; --record-golden then --update-baseline after an intended change (own commit)
- pdh run --profile coding --agent self-improve ...   # self-hosting (the agent brings the selfhost patch; agents name patches with `patches = [...]`): agent.run worktree → self.check → self.eval → self.merge/self.upgrade (human approves); skill pdh-self-hosting
- pdh upgrade --from <worktree> ; pdh daemon info   # build, test, gate, hand the daemon over (sessions resume; ADR 0013)
```

## Phase prompts

Eleven phases take PDH from an empty repo to a daily-driver harness that develops itself. A working agent exists at the end of Phase 3; everything after makes it observable, remote-controllable and extensible.

| Phase | Delivers | Proves |
| --- | --- | --- |
| 0 | Workspace, CI, log types | Tooling and conventions |
| 1 | Kernel with native test plugins | Scopes, DI, remount, log ordering |
| 2 | WASM host, WIT, hot reload | Reload without restart |
| 3 | Model, loop, tools, policy, `pdh run` | A working agent |
| 4 | Blob store, SQLite index, OTel, replay | Observability and evals |
| 5 | Daemon protocol, TUI | UI as a client |
| 6 | Process plugins, UI contributions, native client | Full plugin model |
| 7 | Prompt sections, skills, Creator mode | PDH extends itself safely |
| 8 | Coding toolkit, MCP bridge, web search and fetch, hooks, compaction, subagents in worktrees | PDH codes as well as the tools building it |
| 9 | Providers, agents, external agent CLIs, routing | Daily driver across Claude, OpenRouter, Command Code, Bedrock |
| 10 | Eval gate, self-upgrade with resume, budgets | PDH develops PDH |

### Phase 0: Workspace skeleton

```text
Read docs/design.md (sections Architecture and Observability) and CLAUDE.md.

Set up the PDH Cargo workspace exactly as the crate table in docs/design.md describes:
pdh-kernel, pdh-log, pdh-wit, pdh-wasm-host, pdh-proc-host, pdh-protocol, pdh-daemon,
plus empty plugins/ and clients/ directories. Most crates are empty lib stubs for now.

Implement pdh-log fully:
- The Event struct from the design doc, with serde, and a PluginRef type.
- A JsonlSink that appends events, maintains the hash chain (blake3 over prev_hash + canonical JSON),
  and fsyncs on an explicit flush() call.
- A reader that streams events from a file and verifies the hash chain, reporting the first bad seq.
- Tests: round-trip, chain verification, detection of a tampered line, gap detection in seq.

Also add: rust-toolchain.toml (stable), a justfile with check/test/lint, GitHub Actions running
check, nextest and clippy -D warnings, and Claude Code hooks: post-edit `cargo check --workspace`,
stop hook `just test && just lint`.

Do not start on the kernel. Plan first, then implement.
```

**Done when:** `just test` and `just lint` pass in CI; a tampered JSONL file fails verification with the right seq.

### Phase 1: Kernel

```text
Read docs/design.md (Kernel section) and CLAUDE.md. Implement pdh-kernel.

Build, with native Rust test plugins only (no WASM yet):
1. Scope and Context as specified: disposers run in reverse, TaskTracker + CancellationToken,
   2s grace period then abort, panicking disposers logged and skipped. Child scopes dispose
   before their parent.
2. A Plugin trait for native plugins: manifest() and apply(ctx) -> Result<()>.
3. Plugin registry with states Pending | Active | Disposing | Disposed | Failed.
4. Service registry: provide/inject by versioned name ("model@1"), require/optional/provide from
   the manifest, single-provider by default, collection services as a list. Services are
   Arc<dyn ServiceObj> where ServiceObj exposes call(method, json) -> Result<json>.
5. Dependency-driven mounting: plugins with unmet requires wait as Pending; provider removal
   disposes dependents in reverse dependency order and requeues them; remounts debounced 100ms;
   cycles rejected with the cycle path.
6. Event bus: every emit is assigned a seq and written via pdh-log BEFORE dispatch; bounded
   per-subscriber channels; lagging subscribers produce bus.lagged events.
7. Kernel emits plugin.mounted / plugin.unmounted / service.provider.changed.

Tests must include proptest-based checks that, for random mount/unmount/swap sequences:
no disposer runs twice, no plugin is Active with an unmet require, and log order equals
dispatch order. Keep the kernel under the line budget in CLAUDE.md. Plan first.
```

**Done when:** swapping a provider in a test remounts exactly its dependents, and the log shows unmount → provider change → mount in order.

### Phase 2: WASM host and hot reload

```text
Read docs/design.md (Plugin model and Core WIT interfaces) and CLAUDE.md.

1. In pdh-wit, write the WIT package pdh:core@0.1.0 from the design doc. Target WASI 0.3 with component-model async (wasmtime 46+). Generate host
   bindings with wasmtime::component::bindgen!.
2. In pdh-wasm-host, implement a loader that reads pdh-plugin.toml, validates config against
   its JSON Schema, compiles the component, checks it exports the declared world, and adapts it
   to the kernel's Plugin trait. The host interface (emit, log, config, call-service) routes into
   the plugin's Context so everything is scoped and logged.
3. Capabilities: grant WASI fs/net/exec only as the manifest's [capabilities] allows; default deny.
   Set fuel and memory limits from config.
4. Hot reload exactly as the 6-step flow in the design doc: file watch with 250ms debounce,
   compile and validate the new artifact before touching the old one, keep the old one on failure
   (plugin.reload.failed), otherwise dispose old, remount dependents, record artifact hash.
5. Add a `cargo pdh new-plugin <name> --world tool-plugin` template generator (xtask is fine)
   and one example plugin, plugins/echo-tool, built as a WASI 0.3 component that streams its output (confirm the current Rust target and tooling first).

Integration test: load echo-tool, call it, rebuild it with a changed response, observe the
new behavior without restarting, and verify the log shows the reload with both hashes.
Plan first; call out anything in the WIT that does not survive contact with bindgen.
```

**Done when:** the echo-tool integration test passes and a broken rebuild leaves the old version serving.

### Phase 3: Minimal working agent

```text
Read docs/design.md and CLAUDE.md. Build the smallest useful agent, all as plugins.

1. plugins/model-openai-compat (WASM): implements model-provider against an OpenAI-compatible
   chat completions endpoint with streaming and tool calls. Base URL, model and API key env var
   name come from config (works for DeepSeek, OpenRouter, local servers).
2. plugins/model-anthropic (WASM): same interface against the Anthropic Messages API.
   Support two auth modes: a Console API key, and a long-lived subscription token from
   `claude setup-token` (sent as OAuth bearer). Note in the README that since Apr 2026 subscription
   tokens in third-party harnesses bill per token from Extra Usage, not plan limits; plan-limit use
   goes through model-claude-sdk (2b).
2b. plugins/model-claude-sdk (process plugin): a model-provider that sends each turn through the
   official Claude Agent SDK / `claude -p` logged in with your plan (stream-json), with Claude
   Code's built-in tools disabled and PDH's tools exposed over an in-process MCP server, so Claude
   only proposes tool calls and PDH's loop, policy and log execute them. Identify as PDH; never
   imitate Claude Code. Check Anthropic's current terms for this path before relying on it.
3. tool-registry (native, kernel-adjacent): collects tool@1 providers, runs policy@1, and emits
   the full lifecycle from the design doc (requested, approval.requested, started, output chunks,
   finished with status, context.injected) linked by call_id and cause. A nested call (made by a
   code.run script) has no context.injected: its result goes to the script (ADR 0030).
4. plugins/policy-basic (WASM): allow/deny/ask by tool name and glob rules from config.
5. plugins/tool-fs (read, write, list, search within workspace) and plugins/tool-shell (exec in
   workspace, streaming output). Shell runs without a sandbox for now behind policy=ask.
6. plugins/loop-react (WASM): a plain tool-use loop with max-steps; session state goes through a
   session-store service that folds the log, never held in loop memory.
7. pdh-daemon gains a `pdh run --profile minimal "prompt"` headless mode that prints the
   transcript and answers approval prompts on stdin.
8. plugins/model-mock: a scripted model-provider that replays canned responses and tool calls
   from a fixture file. All loop, registry and lifecycle tests use it; no test calls a real API.

Acceptance: `pdh run` can read a file, edit it and run tests in a sample repo; swapping
model-openai-compat for model-anthropic mid-session via config change continues the session.
Plan first.
```

**Done when:** a real multi-step task completes, and a mid-session model swap shows up in the log without losing history.

### Phase 4: Observability and replay

```text
Read docs/design.md (Observability) and CLAUDE.md.

1. Content-addressed blob store (blake3) under the session dir; pdh-log moves payloads over
   a size threshold (default 8 KB) into blobs and stores the hash.
2. SQLite index built incrementally from JSONL: events(seq, ts, topic, source, call_id, cause)
   plus FTS on text payloads. The JSONL stays the source of truth; the index can be rebuilt.
3. `pdh log` CLI: tail, filter by topic/plugin/call_id, show a tool call as a causal tree,
   verify the hash chain.
4. plugins/otel-exporter (native or process): sessions as traces, turns as spans, tool calls as
   child spans, gen_ai.* attributes per the OTel GenAI semantic conventions, OTLP export.
   Unloading it must not affect the log.
5. `pdh replay <session> [--swap service=plugin] [--live-tools]`: re-feed user inputs, replay
   recorded tool results by default, write a new session log, and print a diff of model
   responses and tool-call sequences.
6. Batch model.chunk events at 50ms and measure log overhead per turn; report numbers.
7. Secret redaction: before any event is written, run a redaction pass (API key formats,
   private keys, .env-style KEY=value, configurable patterns, and known credential values from
   credentials@1). Redacted spans are replaced with a marker and a hash so replay can tell they
   differed. Add tests with real-looking fake secrets.

Plan first.
```

**Done when:** a Phase 3 session can be inspected as a call tree, exported to Jaeger, and replayed against a different model with a readable diff.

### Phase 5: Daemon protocol and TUI

```text
Read docs/design.md (Daemon protocol and UI) and CLAUDE.md.

1. pdh-protocol: the v1 methods and notifications from the design doc as typed serde enums,
   JSON-RPC 2.0 framing, and a protocol version handshake.
2. pdh-daemon: serve it over a Unix socket and a WebSocket on 127.0.0.1 with a random token
   written to the session dir. Clients subscribe to topics; reconnect resumes via log.read
   from last seq.
3. clients/tui with ratatui: session list, live transcript with collapsible tool calls (built from
   lifecycle events), approval prompts, plugin manager (list, load, unload, edit config), and a
   log view. Shell output panes use libghostty-vt if its Rust bindings are usable; otherwise
   vt100 crate, behind a trait so it can be swapped.
4. `pdh run` from Phase 3 becomes a thin protocol client too.
5. Session ergonomics: resume any session, fork a new session from any turn, full-text search
   across past sessions (Phase 4 index), image paste into the composer (stored in the blob store),
   and desktop notifications when an agent is waiting on approval or finishes.

Acceptance: kill and restart the TUI mid-turn and it reattaches with full history; hot-reload
a tool plugin from the TUI's plugin manager and watch the reload events appear live.
Plan first.
```

**Done when:** the TUI is the daily driver for a session and survives its own restarts.

### Phase 6: Full plugin model

```text
Read docs/design.md and CLAUDE.md.

1. pdh-proc-host: spawn, supervise and restart out-of-process plugins speaking JSON-RPC over
   stdio, adapting them to the kernel Plugin trait with the same manifest. Write a Python
   example tool and a subagent plugin that wraps the Claude Code CLI in -p mode as a tool.
2. Sandbox: define sandbox@1 (create, exec with streaming output, copy in/out, destroy, with
   mounts, network and resource limits as parameters) and implement an Apple Containers provider
   for macOS: workspace mounted read-write, everything else read-only, network off unless the
   policy grants it, one container per session reused across tool calls. tool-shell and process
   plugins run inside it. Keep the interface free of Apple-specific types so a Docker provider
   for Linux and Windows can drop in later.
3. ui-plugin world: the declarative view tree from the design doc. Implement plugins/cost-panel
   (tokens and spend per session) and render it in the TUI.
4. Native client on GPUI: transcript, approvals and the same view-tree renderer. First write an ADR
   choosing between the three native options in the design doc (pumi plugin, pumi-gpuix, plain GPUI); the client is outside the kernel either way.
5. Profiles with layered patches: built-in -> profile -> $PDH_HOME -> --patch files.

Acceptance: the same cost-panel plugin renders in the TUI and native client unchanged; a crashed process
plugin is restarted and its in-flight calls end with status error in the log.
Plan first; write ADRs for the sandbox and view-tree decisions.
```

**Done when:** a third-party plugin in any of the three hosts can add a tool, a policy and a UI panel without touching PDH source.

### Phase 7: Self-extension (prompts, skills, Creator mode)

```text
Read docs/design.md (Self-extension section) and CLAUDE.md.

1. Prompt as plugins: add prompt-section@1 (collection) and a prompt-assembler plugin with
   ordering, a token budget that drops optional sections first, and one context.injected event
   per section. Move every hard-coded prompt string from Phase 3 into section plugins
   (base persona, tool guidance, project rules from AGENTS.md/CLAUDE.md if present).
2. Skills: add skill@1 (collection) and a load_skill tool. Only names and descriptions go into
   the prompt; bodies load on demand and are logged as context.injected.
3. Write the pdh-plugin-authoring skill: manifest, hosts, capabilities, each pdh:core world with
   a minimal working example, scaffold/build/validate/test commands, events to emit, and common
   failures. Generate the WIT excerpts and examples from the real WIT files and templates, and add
   a CI check that fails when the skill drifts from them.
4. pdh.creator plugin with the tools in the design doc: pdh_inspect, pdh_log_query,
   plugin_scaffold, plugin_build, plugin_trial (throwaway child kernel with mock services),
   plugin_promote, plugin_rollback, mode_save. A creator profile = default plugins + pdh.creator +
   a creator prompt section describing the inspect -> scaffold -> build -> trial -> approve ->
   promote loop.
5. Guardrails exactly as listed in the design doc: WASM/process only, capability ceiling,
   mandatory approval for promote and for changes to policy, prompt-assembler or pdh.creator,
   provenance (source hash, artifact hash, session id) on every promote, auto-rollback on failed
   mount or health check, and `pdh --safe`.

Acceptance, run from the TUI in creator mode with no human code edits:
- "Add a tool that counts TODO comments in the workspace": the agent scaffolds, builds, trials,
  asks for approval, promotes, then calls the new tool in the same session; the log shows the
  whole chain with hashes.
- A deliberately broken request (plugin that panics on mount) is caught in trial and never
  reaches the live kernel.
- "Add a prompt section that makes answers terse, and save this setup as mode 'terse'" produces
  a section plugin and a profile that boots with it.
- An attempt to modify policy@1 without approval is refused and logged.
Plan first; write an ADR on the self-modification guardrails.
```

**Done when:** PDH builds and loads a working plugin for itself from a single request, and cannot weaken its own guardrails without a human saying yes.

### Phase 8: Coding parity

```text
Read docs/design.md and CLAUDE.md. Goal: PDH is as capable a coding agent on a Rust workspace
as the tool building it.

1. Coding tools (WASM plugins unless noted):
   - edit: exact string replace and unified-diff apply, with a clear error when a match is
     missing or ambiguous; whole-file write only for new files.
   - search: ripgrep-backed content search and glob, with result caps.
   - diagnostics: run cargo check/clippy/test with JSON output and return structured errors
     (file, line, message, suggestion). Optional process plugin wrapping rust-analyzer over LSP
     for go-to-definition, references and hover.
   - git: status, diff, branch, commit, log; no push or force operations without approval.
2. Context compaction: a compactor plugin that, near a configurable share of the context window,
   summarizes older turns into a context.compacted event and rebuilds the prompt from the summary
   plus recent turns. The log keeps everything; only the model's view shrinks. Make the threshold
   and strategy swappable.
3. Native subagents: a subagent tool that spawns a child session with its own agent profile,
   tools and budget, optionally in a fresh git worktree, and returns a result summary. Child
   sessions are linked by cause in the log and shown nested in the TUI.
4. Project rules: load AGENTS.md / CLAUDE.md from the workspace as a prompt section.
5. mcp-bridge (process plugin): connect to MCP servers listed in config (stdio and streamable
   HTTP), expose each server's tools as tool@1 providers named server.tool, so they pass through
   policy and the log like any other tool. Reconnect on failure; hot-add servers from config.
6. web-fetch@1 with providers tried in order: local (HTTP GET + HTML-to-Markdown in WASM,
   size cap, robots respected), Jina Reader (r.jina.ai, optional free API key), Firecrawl (for
   JavaScript-heavy pages; free plan has 2 concurrent requests).
7. web-search@1 with providers: Tavily (primary), Exa (secondary). The router falls back when
   one errors or runs out of credits and records credits used per provider for the cost panel.
8. All fetched or searched content is tagged untrusted in the log, delivered only as tool
   results (never as prompt sections), and wrapped with a marker the prompt tells the model to
   treat as data. Add a test page containing injected instructions and assert they are not
   followed.
9. hooks plugin: user-defined shell commands bound to bus events (after edit, before tool,
   end of turn), configured in TOML. A hook can annotate (output added as context) or block
   (non-zero exit stops the action with its message). Example: cargo check after every Rust edit.

Acceptance: on the PDH repo itself, PDH fixes a seeded bug across two crates (find, edit, run
tests, commit) and finishes a long task that crosses the compaction threshold without losing
the thread. Two subagents work in parallel worktrees without touching each other's files. A GitHub MCP
server's tools work through the bridge; a docs lookup uses search plus fetch; the cargo-check
hook feeds errors back after an edit.
Plan first.
```

**Done when:** you would hand PDH a routine PDH issue instead of opening Claude Code.

### Phase 9: Providers and agents (daily driver)

```text
Read docs/design.md (Daily driver: providers and agents) and CLAUDE.md.

1. credentials@1 backed by the OS keychain; `pdh auth add <provider>`; secrets never logged.
2. model-catalog@1: models with context window, tool and thinking support, and pricing,
   refreshed from provider model lists where available.
3. Provider plugins/presets: Anthropic (API key or setup-token, with the Extra Usage note),
   OpenRouter (openai-compat preset, required headers, live model list), Command Code
   (openai-compat preset for the Provider API), AWS Bedrock (new model-bedrock plugin on
   Converse/ConverseStream with SigV4 and the AWS credential chain), local Ollama/LM Studio.
4. Agent profiles: TOML files naming model(s), prompt sections, tools, policy and budget.
   TUI commands /agent and /model switch mid-session; subagents take a profile name.
5. External agents: process plugins for Claude Code and Codex, speaking ACP
   where supported and headless CLI mode otherwise, with their tool calls mapped into PDH
   lifecycle events.
6. router plugin: per-request provider choice from the profile's model list, fallback on rate
   limits and outages, model.routed events, token and dollar budgets per agent and session.
7. Cost panel (ui-plugin) showing spend per provider, agent and session.

Acceptance: one session plans with a Claude agent, delegates two tasks to OpenRouter-backed
workers and one to a Claude Code subagent, and finishes on Bedrock after a forced Anthropic
rate-limit triggers fallback; the cost panel and log account for every call. Plan first.
```

**Done when:** PDH is the only tool you open for agent work, whichever model or agent you want.

### Phase 10: Self-hosting

```text
Read docs/design.md and CLAUDE.md. Goal: PDH safely improves PDH.

1. Eval suite: a fixed set of tasks on fixture repos (bug fixes, small features, refactors)
   plus golden recorded sessions. `pdh eval run [--agent <profile>]` scores pass rate, turns,
   tokens and cost per task and compares against a stored baseline. Uses Phase 4 replay.
2. Eval gate: any self-made change (Creator promote, or a PDH repo branch built by PDH) must
   run the suite; a regression beyond configured thresholds blocks promote/merge and is logged.
3. Self-upgrade: `pdh upgrade --from <worktree>` builds the daemon from a worktree, runs tests
   and the eval gate, then hands off: new daemon starts, takes over the socket, resumes every
   session from the log, old daemon exits. On failure the old daemon keeps running. Clients
   reconnect via Phase 5 resume.
4. Budgets: hard per-task and per-day limits for self-improvement runs, enforced by the router.
5. A self-hosting skill describing the workflow: branch in a worktree, implement, test, eval,
   ask for approval, upgrade.

Acceptance: asked to add a small kernel feature, PDH implements it in a worktree, passes tests
and the eval gate, asks for approval, upgrades itself, and the session that made the change is
still live afterwards with the full history. A deliberately worse change is blocked by the gate.
Plan first; write ADRs for the eval thresholds and the upgrade handoff.
```

**Done when:** PDH ships a change to its own kernel, upgrades itself without losing your session, and refuses changes that make it worse.


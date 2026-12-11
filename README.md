# PDH

PDH is an agent harness written in Rust. Its kernel is small: it mounts, unmounts and wires
plugins, and nothing else. Everything else is a hot-reloadable plugin, including model adapters,
the agent loop, tools, policy, sessions and the UI. Plugins come in three forms: WebAssembly
components (WASI 0.3), native Rust, and supervised processes. Every bus event goes into an
append-only log before it is dispatched, so you can trace, replay and index any session from the
log alone.

PDH runs as a daemon. The native GUI, the TUI and `pdh run` are clients of that daemon. PDH is now
developed through its own self-hosting loop.

## Features

### Foundations
- **Kernel:** scopes and disposers, a service registry that remounts dependents when a provider
  changes, and an event bus (ADR 0001). The budget is 5,000 lines, not counting tests.
- **Plugins:** a WASM host (ADR 0002), a general service world (ADR 0015), native plugin
  factories (ADR 0016), and supervised process plugins (ADR 0006).
- **Event log:** replay, an index, OpenTelemetry export and redaction (ADR 0004).
- **Daemon protocol:** clients start the daemon when they need it (ADR 0005).

### Agent
- **Providers** (ADR 0011):
  - Claude on your plan through `claude -p` (`claude-plan`)
  - Anthropic
  - OpenRouter
  - Command Code
  - Bedrock
  - a local OpenAI-compatible server (LM Studio, Ollama, or the Local model card in Settings)
- **Model catalog:** context size, tool support and prices (`pdh models`).
- **Router:** fallback between providers, plus budgets (ADR 0011).
- **Agents:** `default`, `plugin-maker` and (in builds from source, not releases) `self-improve` are built in. You can add your own in
  `$PDH_HOME/agents` or `<workspace>/agents`. External agent CLIs (Claude Code, Codex, Devin)
  can also run as agents.
- **Tools:**
  - fs, edit, search, cargo diagnostics, git and shell
  - web search through provider plugins (Tavily, Exa, Firecrawl), and web fetch with caching,
    token budgets, a prompt-based extract mode and an SSRF guard (ADR 0028)
  - an MCP bridge, hooks such as cargo check after Rust edits, and compaction (ADR 0010, 0031)
- **Subagents:** `agent.run` runs subagents, each in its own git worktree.

### Working modes
- **Session modes:** ask, auto and plan. Plan mode is read-only and ends with a plan you approve,
  edit or send back. Sessions also get memory and the standard skill folders (ADR 0018, 0019).
- **Messages during a turn:** steer them into the running turn, or queue them for the next one
  (ADR 0021).
- **Codemax:** a per-session switch. A plan model plans, an implement model implements, and a
  review model reviews (ADR 0025). If the implementer gets stuck, the planner takes the turn back
  (ADR 0029).
- **Code mode:** `code.run` runs a short JavaScript script. Its tool calls go through the tool
  registry and its policy (ADR 0030).

### Work management
- **Task list:** subagent work goes from pending to done to merged, and you merge or discard it
  from the GUI (ADR 0022).
- **Todos:** agents propose work for later, and people triage it in the Tasks panel (ADR 0032).
- **Main session:** one session per home that hands work to other sessions and gets their answers
  back. It comes with the Agents panel (ADR 0023).
- **Software factory, `factory` patch:**
  - per-repo checks in `.pdh/project.toml` and a reviewer session gate task merges (ADR 0026);
  - pipelines are declared stages (agent, implement, check, review, gate, merge) with loops,
    fan-out and resume after a restart (ADR 0027). See `pipelines/` for examples.

### Self-extension
- **Prompts and skills as plugins:** the system prompt is assembled from prompt plugins, and
  skills load on demand (ADR 0009).
- **Creator mode:** the agent scaffolds, builds, trials and promotes plugins. A human always
  approves a promotion.
- **Eval gate:** an eval suite on fixture repos plus golden recorded sessions, judged against a
  baseline (ADR 0012).
- **Self-upgrade:** the daemon is handed over to a gated build, and every session resumes from
  its log (ADR 0013).

### Isolation
- `sandbox@1` has an Apple Containers backend (ADR 0006). Shell tools and process plugins run in
  a container per session (`profiles/patches/sandbox-apple.toml`). File, search, cargo and git
  tools still run on the host.

### Clients
- **GUI:** the native macOS client is built on GPUI (ADR 0008).
  - Layout (ADR 0034): header, one right side panel (Tasks, Pipelines, Terminal, right views),
    session tabs (Chat, Trajectory, Plan), the composer with its session controls, and a footer.
  - Plugins contribute the UI through a view tree (ADR 0007, 0017, 0033). Composer commands are
    plugins too (ADR 0014).
  - Terminals run in the daemon (ADR 0020).
- **TUI:** `pdh tui`.
- **Settings:** agent CLIs, provider keys (stored in the keychain), plugins and patches, budgets,
  models and the default profile (ADR 0024).

### Observability
- `pdh log tree|stats|search|export`, and `pdh replay`, which can replay a session with a
  component swapped (ADR 0004).
- Token burn: `pdh log stats --tokens` breaks usage down by provider, model, agent and purpose
  (ADR 0031).
- Spend summary in the GUI header, and `pdh codemax stats` for codemax handbacks.

## Quick start

To try it without an API key, run the agent on the sample repo with the scripted mock model:

```sh
just dev                     # builds the plugins, then runs it on a temporary copy of fixtures/sample-repo
pdh run --profile mock --workspace fixtures/sample-repo --yes "Fix the failing test"
                             # edits the tracked fixture in place; undo with: git checkout fixtures/sample-repo
```

With a real model:

```sh
pdh auth add <provider>      # store a key in the OS keychain; pdh auth list shows them
pdh tui                      # or: pdh gui
pdh run --profile coding --workspace <repo> "..."
```

`coding` is the daily-driver profile. By default it uses Claude on your plan through `claude -p`,
with Command Code as the fallback. `minimal` runs without Claude. Profile patches add features on
top of a profile, for example `--patch profiles/patches/sandbox-apple.toml`.
`pdh --safe <command>` loads only built-in plugins. `pdh daemon [stop|status]` and
`pdh daemon info` manage the daemon.

## For Development

macOS is the supported development platform for now: Apple silicon first, Intel via the universal
build. The workspace also compiles on Linux (CI does), but `just init` and `just release` do not
support either Linux or Windows yet.

Prerequisites:

- macOS with the Xcode Command Line Tools (`xcode-select --install`). Building the GUI needs full
  Xcode, because it compiles its shaders with `xcrun metal`; on Xcode 16+ also
  `xcodebuild -downloadComponent MetalToolchain`. The daemon, the TUI and the CLI build without it.
- Rust through [`rustup`](https://rustup.rs). `rust-toolchain.toml` pins the channel, its components
  (rustfmt, clippy) and the `wasm32-wasip2` target; rustup installs them on first use.
- [`just`](https://github.com/casey/just) and [`cargo-nextest`](https://nexte.st) for the recipes
  and the tests.
- Zig 0.15 for the GUI's and the TUI's terminal (pdh-vt builds libghostty-vt with it), plus
  `python3`, `jq`, `git` and `curl`.
- wasi-sdk 24.0, which `scripts/wasi-sdk.sh` fetches once into `$PDH_HOME/toolchains`
  (`just plugins` and `just test` run it for you).

```sh
just init                    # checks all of the above and installs what it can; idempotent
```

Builds:

```sh
just plugins                 # build all WASM and process plugins into ./plugins-dist
cargo build -p pdh-daemon    # the `pdh` binary
cargo build -p pdh-tui       # the TUI
cargo build -p pdh-gui       # the native client (macOS)
just build                   # all of the above (or: just build gui|tui|daemon|plugins)
```

Running:

```sh
pdh daemon status            # clients (the GUI, the TUI, pdh run) start the daemon on demand
just gui                     # build and start the native client
pdh tui                      # the TUI (cargo build -p pdh-tui first)
pdh run --profile coding --workspace <repo> "..."   # the CLI, without a client
```

Tests and checks:

```sh
just test                    # the workspace and the plugin crates (cargo nextest)
just lint                    # fmt check and clippy, for the workspace and plugins/
cargo nextest run -p <crate> # one crate
cargo check --workspace
```

Releases are `just release`, which packs `dist/pdh-<version>-macos-<arch>.tar.gz` and a universal
one; `docs/releasing.md` covers what they contain, how to verify them and what CI still has to do.

- `cargo pdh new-plugin <name> --world <tool|model|policy|loop|ui|prompt|command|service>-plugin`
  creates a plugin from the templates in `crates/pdh-templates`.
- `cargo pdh gen-skill [--check]` regenerates `skills/pdh-plugin-authoring/SKILL.md`. CI fails
  if the file has drifted.
- `pdh eval run [--agent <name>] [--task <glob>]` runs the eval suite in `evals/`, gated on
  `evals/baseline.json` and `evals/gate.toml`. See `evals/README.md`.
- **Self-hosting:** `pdh run --profile coding --agent self-improve ...` runs the loop: a subagent
  works in a worktree, then `self.check`, then `self.eval` (the gate), then `self.merge` or
  `self.upgrade`, which a human approves. See `skills/pdh-self-hosting`. To hand the daemon over
  by hand, use `pdh upgrade --from <worktree>` or `just upgrade`, and `just rollback` to undo.
  Self-hosting needs PDH's source: release builds leave it out (ADR 0043).

## Repository layout

| Path | What's there |
| --- | --- |
| `crates/` | The kernel (`pdh-kernel`), daemon and CLI (`pdh-daemon`), WASM and process hosts, log, index, OTel, protocol, sandbox, terminal, review, templates and WIT |
| `plugins/` | First-party WASM plugins: models, router, loop, tools, prompts, policy, compactor, code mode, web, UI views |
| `proc-plugins/` | Rust process plugins: `agent-cli`, `mcp-bridge`, `model-claude-sdk` |
| `plugins-proc/` | Script process plugins (`example-tool-py`, `subagent-claude`), copied as they are |
| `clients/` | `gui` (GPUI) and `tui` |
| `profiles/` | Profiles (`coding`, `minimal`, `main`), providers, external agents, patches, and test profiles (`test/mock*.toml`) |
| `agents/` | Built-in agents: `self-improve`, and the factory reviewer |
| `pipelines/` | Built-in pipelines: `fix`, `issue-to-pr` |
| `evals/` | The eval suite: tasks, checks, fixtures, goldens, baseline and gate |
| `fixtures/` | Test fixtures: the sample repo, providers, sessions, MCP, web, views |
| `catalog/` | The model catalog (`models.toml`) |
| `skills/` | `pdh-plugin-authoring` (generated) and `pdh-self-hosting` |
| `docs/` | The design doc and the ADRs |
| `xtask/` | `cargo pdh` (`new-plugin`, `gen-skill`) |
| `scripts/` | Build helpers: `just init`, `just release`, WASI SDK setup, target sweeping (and its test) |

## Docs

- `docs/design.md`: the architecture (kernel, plugin model, WIT interfaces, observability, daemon
  protocol, self-extension, providers).
- `docs/adr/`: the decisions, 0001 to 0039.
- `docs/releasing.md`: how a release is built, what the tarballs contain, how to verify them.
- `ROADMAP.md`: what comes next, the software factory.
- `CLAUDE.md`: the project rules and commands that agents follow.
- `skills/pdh-plugin-authoring/SKILL.md`: how to write a plugin.

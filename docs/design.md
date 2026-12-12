# PDH: Design Doc & Phase Prompts

Nov 3, 2026 · @Paul Doronila

## Overview

PDH is a Rust agent harness with a tiny kernel and everything else as a hot-reloadable plugin, modeled on dsh's Cordis architecture. The kernel only mounts, unmounts and wires plugins, and records every interaction to an append-only log. Model adapters, the agent loop, tools, sandbox, approvals, sessions and every UI are plugins.

**Goals**

- A kernel small enough to read in an afternoon (target under 5k lines of Rust).
- Any capability swappable at runtime without restarting the session.
- Every tool call and context injection traceable and replayable from the log alone.
- Third-party plugins sandboxed by default (capability-based, resource-limited).
- UI-agnostic: the kernel is a headless daemon; TUI, web and native UIs are clients.

**Non-goals for v1**

- Multi-machine or distributed agents.
- A plugin marketplace or signing infrastructure (a local plugin directory is enough).
- Running npm/dsh plugins unmodified.

**Principles taken from Cordis**

1. Every side effect returns a disposer, held by the plugin's scope.
2. Unloading a plugin runs its disposers in reverse; reload is unload then load.
3. Plugins depend on services, not on each other; swapping a provider remounts its dependents.
4. The kernel knows nothing about agents.

## Architecture

PDH runs as one daemon process. UIs connect over a local protocol; plugins load into one of three hosts, and all of them talk only through the kernel.

&#91;embedded content: PDH architecture · 3 clients, kernel, 3 plugin hosts\]

The kernel is the only path between parts, which is what makes the log complete without plugins opting in.

**Workspace layout (Cargo workspace)**

| Crate | Role | Depends on |
| --- | --- | --- |
| `pdh-kernel` | Scopes, registries, event bus, log writer | tokio, tracing |
| `pdh-log` | Event record types, JSONL sink, blobs, redaction, reader | serde |
| `pdh-index` | SQLite index and full-text search over session logs | rusqlite |
| `pdh-wit` | WIT files for all core worlds; generated bindings | wasmtime |
| `pdh-wasm-host` | wasmtime embedding, component loading, file-watch reload | wasmtime |
| `pdh-proc-host` | Spawn and supervise out-of-process plugins | tokio::process |
| `pdh-native` | Native plugin factories and `NativeHost` (ADR 0016); the tool registry and host exec | pdh-kernel |
| `pdh-sandbox` | `sandbox@1` providers (Apple Containers) | tokio::process |
| `pdh-credentials` | OS keychain and the AWS credential chain behind `credentials@1` | keyring-core, aws-config |
| `pdh-creator` | Creator mode: scaffold, build, trial, promote plugins | pdh-templates |
| `pdh-templates` | `cargo pdh new-plugin` templates, one per world | |
| `pdh-catalog`, `pdh-otel` | Pure data shared by the daemon and WASM plugins: model prices and lists; spans as OTLP JSON | serde_json |
| `pdh-daemon` | Binary: boots kernel, loads profile, serves protocol | all above |
| `pdh-protocol` | Client/daemon message types (shared with UIs) | serde |
| `pdh-client` | Client logic shared by the TUI and native client | pdh-protocol |
| `plugins/*` | One crate per first-party plugin, built as a WASI 0.3 component | pdh-wit |
| `proc-plugins/*` | Process plugins: Claude SDK model, MCP bridge, external agent CLIs | |
| `clients/tui`, `clients/gui` | UI clients | ratatui / GPUI, pdh-client |

**Profiles.** A profile is a TOML file listing plugins and their config, like dsh's profile plus patch files. `pdh --profile minimal` loads model + loop + shell + fs; other profiles add plugins. Config changes to a mounted plugin trigger its reload.

## Kernel

The kernel owns four things: scopes, the plugin registry, the service registry, and the event bus that feeds the log. It has no concept of models, tools or sessions.

### Scopes and disposers

Every mounted plugin gets a `Context` that owns a `Scope`. Anything the plugin does through the context is recorded in the scope and undone when the scope drops.

```rust
pub struct Scope {
    id: ScopeId,
    plugin: PluginId,
    parent: Option<ScopeId>,           // child scopes for sub-features
    disposers: Vec<Disposer>,          // run in reverse on drop
    tasks: tokio_util::task::TaskTracker,
    cancel: tokio_util::sync::CancellationToken,
    state: ScopeState,                 // Pending | Active | Disposing | Disposed | Failed
}

pub type Disposer = Box<dyn FnOnce() + Send + 'static>;

impl Context {
    pub fn provide(&self, name: ServiceName, svc: ServiceObj) -> Result<()>;
    pub fn inject(&self, name: &ServiceName) -> Option<ServiceObj>;
    pub fn on(&self, topic: Topic, h: Handler) -> Result<()>;
    pub fn emit(&self, topic: Topic, payload: Value) -> Result<()>;
    pub fn spawn<F: Future<Output = ()> + Send + 'static>(&self, f: F);
    pub fn child(&self, name: &str) -> Context;   // nested scope
}
```

Disposal order: cancel the token, give tracked tasks a grace period (default 2 s), abort the rest, run disposers in reverse, then mark the scope `Disposed` and emit `plugin.unmounted`. A panicking disposer is logged and skipped; the rest still run.

### Service registry and dependency-driven remount

A service is a named, versioned interface (`model@1`, `tool-registry@1`). Plugins declare in their manifest which services they `require`, `optional`ly use, and `provide`.

- A plugin with unmet `require` entries stays `Pending` and mounts automatically when a provider appears.
- When a provider unmounts or is replaced, every plugin that required it is disposed and re-queued as `Pending`, in reverse dependency order. Remounts are debounced (default 100 ms) so a profile reload causes one wave, not many.
- Only one active provider per service name by default. Multi-provider services (`tool@1`) are declared `collection` and expose a list instead.
- Cycles are rejected at mount time with the cycle path in the error.

Session state must survive remounts, so it lives in the `session-store` service, never in the agent loop's memory.

### Event bus

Topics are dotted strings (`tool.call.started`). Handlers are async and run on the kernel's runtime. Every `emit` is written to the log *before* dispatch, with a sequence number and the emitting scope, so the log order is the delivery order. Backpressure: bounded channel per subscriber; a slow subscriber gets dropped events counted and logged as `bus.lagged`, never blocks the kernel.

### What is not in the kernel

HTTP, config file parsing beyond the profile manifest, model APIs, the sandbox, policy, UI. If a feature can be a plugin, it is.

## Plugin model

WASM components are the default plugin format; out-of-process is the escape hatch; native extensions are reserved for the few things that need host access. All three present the same manifest and the same service contracts to the kernel.

| Host | Use for | Isolation | Reload |
| --- | --- | --- | --- |
| WASM (wasmtime 46+, component model, WASI 0.3) | Model adapters, agent loops, policy, most tools | Capability handles only; fuel and memory limits | Drop instance, instantiate new component |
| Out-of-process (JSON-RPC 2.0 over stdio) | Subagents wrapping other CLIs, Python/Node tools, anything needing a full OS | OS process; runs inside the sandbox plugin | Restart process |
| Native extension (compiled into the daemon) | Protocol server, sandbox driver, log sinks | None (trusted) | Daemon restart only |

### Manifest

Each plugin ships a `pdh-plugin.toml` next to its artifact:

```toml
[plugin]
id = "pdh.tool.shell"
version = "0.1.0"
kind = "wasm"                 # wasm | process | native
artifact = "shell.wasm"

[services]
provide = ["tool@1"]
require = ["sandbox@1"]
optional = ["approvals@1"]

[capabilities]               # what the host may grant; denied by default
fs = ["workspace:rw"]
net = []
exec = true

[config]                     # JSON Schema, validated before mount
schema = "config.schema.json"
```

### Hot reload flow

1. The WASM host watches each plugin directory; a changed artifact or manifest emits `plugin.changed` (debounced 250 ms).
2. The new component is compiled and validated against its declared WIT worlds *before* touching the running one. Failure logs `plugin.reload.failed` and leaves the old version mounted.
3. The kernel disposes the old scope (cancel, grace, abort, disposers) and emits `plugin.unmounted` with the old version.
4. Dependents of any services it provided are disposed in reverse dependency order.
5. The new version mounts with a fresh scope; dependents remount in forward order. `plugin.mounted` records the new version and artifact hash.
6. In-flight tool calls owned by the old version end with status `aborted_by_reload` in the log; the agent loop decides whether to retry.

### Async across the WASM boundary

Target WASI 0.3 from day one. It is the current stable release, ratified in June 2026, and Wasmtime 46+ runs 0.3 components with component-model async on by default. That gives native `async func`, `stream<T>` and `future<T>` in WIT, so streaming model output and tool output are typed streams instead of host-side resources, and cancellation is dropping the future. Rust guest bindings come from the `wasip3` crate; guest toolchains are younger than the runtime, so pin wasmtime and binding versions and keep the out-of-process lane as the fallback for anything that hits a toolchain gap.

## Core WIT interfaces

Five worlds cover v1. These are starting shapes for Phase 2, not final contracts; keep them in `pdh-wit/wit/` and version the package (`pdh:core@0.1.0`).

```wit
package pdh:core@0.1.0;

interface types {
  type json = string;                       // serialized JSON; typed later
  record message { role: string, content: json }
  record tool-spec { name: string, description: string, input-schema: json }
  record tool-call { call-id: string, name: string, input: json }
  variant tool-result { ok(json), error(string), denied(string) }
  record usage { input-tokens: u32, output-tokens: u32, cached-tokens: u32 }
}

// Host-provided to every plugin: the Context surface
interface host {
  use types.{json};
  emit: func(topic: string, payload: json);
  log: func(level: string, msg: string);
  config: func() -> json;
  call-service: async func(service: string, method: string, args: json) -> result<json, string>;
}

interface model-provider {
  use types.{message, tool-spec, usage, json};
  record request { model: string, messages: list<message>, tools: list<tool-spec>, params: json }
  variant chunk { text(string), thinking(string), tool-call-delta(json) }
  // chunks stream in; the future resolves with usage or an error when the stream ends
  complete: async func(req: request) -> result<tuple<stream<chunk>, future<result<usage, string>>>, string>;
}

interface tool {
  use types.{tool-spec, tool-call, tool-result};
  specs: func() -> list<tool-spec>;
  // incremental output on the stream; final result on the future; dropping both cancels
  invoke: async func(call: tool-call) -> tuple<stream<string>, future<tool-result>>;
}

interface policy {
  use types.{tool-call};
  variant decision { allow, deny(string), ask(string) }
  decide: async func(call: tool-call) -> decision;
}

interface agent-loop {
  use types.{json};
  run-turn: async func(session-id: string, user-input: json) -> result<json, string>;
}

interface ui-contribution {
  use types.{json};
  views: func() -> list<string>;
  render: func(view: string, state: json) -> json;   // declarative view tree
}

world tool-plugin { import host; export tool; }
world model-plugin { import host; export model-provider; }
world policy-plugin { import host; export policy; }
world loop-plugin { import host; export agent-loop; }
world ui-plugin { import host; export ui-contribution; }
```

Message `content` carries typed parts from day one: text, and image (a blob-store hash plus media type), so pasted screenshots work without changing the contract later.

The agent loop never calls tools directly. It asks the `tool-registry` service (a kernel-adjacent native plugin) to dispatch, and the registry runs policy, emits lifecycle events and routes to the provider. That single dispatch path is what makes the tool-call log complete.

## Observability

One append-only log per session is the source of truth; tracing spans and OpenTelemetry export are views over it. The kernel writes every bus event and every service call before dispatch, so plugins get observability without opting in.

### Event record

```rust
#[derive(Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,                 // monotonic per session, gap-free
    pub ts: DateTime<Utc>,
    pub session: SessionId,
    pub topic: String,            // "tool.call.started"
    pub source: PluginRef,        // plugin id + version + artifact hash
    pub scope: ScopeId,
    pub cause: Option<u64>,       // seq of the event that caused this one
    pub span: Option<SpanId>,     // links to tracing / OTel
    pub payload: serde_json::Value,
    pub prev_hash: [u8; 32],      // hash chain for tamper evidence
}
```

Storage: JSONL for v1 (one file per session, fsync on turn boundaries), SQLite index added in Phase 4 for querying. Large payloads (file contents, long tool output) go to a content-addressed blob store; the event holds the hash.

### Tool-call lifecycle

&#91;embedded content: tool-call lifecycle · policy branch, approval, single terminal record\]

All records for one call share a `call_id`, and each carries `cause` pointing at the record before it, so any call can be rebuilt as a tree from the log alone.

### Other recorded events

- **Model turns:** `model.request` (full messages, tools, params), `model.chunk` (batched), `model.response` (usage, latency, stop reason).
- **Context:** every injection into the prompt (`context.injected`) with its source plugin, so you can answer "why did the model see this?"
- **Plugin lifecycle:** `plugin.mounted`, `plugin.unmounted`, `plugin.reload.failed`, `service.provider.changed`. A hot-swapped loop shows up exactly where it took effect.
- **Kernel health:** `bus.lagged`, `scope.dispose.timeout`, `disposer.panicked`.

### OpenTelemetry

An exporter plugin maps sessions to traces, turns to spans and tool calls to child spans, using the OTel GenAI semantic conventions (`gen_ai.*` attributes). It subscribes to the bus like any other plugin and can be unloaded without affecting the log.

### Replay

`pdh replay <session> --swap model=pdh.model.other` reads the log, re-feeds user inputs, and either replays recorded tool results (deterministic) or re-executes tools (live). Output is a second log plus a diff of model responses and tool calls. This is the eval loop for the software factory.

## Daemon protocol and UI

The kernel never renders anything. `pdh-daemon` serves JSON-RPC 2.0 over a Unix socket (local clients) and a WebSocket on 127.0.0.1 (browser clients); every UI is a client of that protocol.

### Protocol surface (v1)

| Method / notification | Direction | Purpose |
| --- | --- | --- |
| `session.create`, `session.list`, `session.attach` | client → daemon | Manage sessions |
| `session.delete` | client → daemon | Stop a session and remove it (and its subagents) from disk |
| `turn.submit`, `turn.cancel` | client → daemon | Send user input, interrupt |
| `session.settings`, `session.configure`, `session.mode_submit` | client → daemon | Read or change mode, patches, agent between turns; set the mode then submit as one step (ADR 0018, 0019) |
| `terminal.open`, `terminal.input`, `terminal.run`, `terminal.resize`, `terminal.close`, `terminal.list` | client → daemon | A session's shells, in the daemon so every client shares them; the agent reaches the same tabs through its `terminal.*` tools (ADR 0020) |
| `approval.respond` | client → daemon | Answer an `ask` from policy |
| `plugin.list`, `plugin.load`, `plugin.unload`, `plugin.config.set` | client → daemon | Plugin manager |
| `log.read` (from seq, filter by topic) | client → daemon | Backfill and history |
| `event` | daemon → client | Live stream of log events the client subscribed to |
| `view.update` | daemon → client | Declarative view trees from UI-contribution plugins |

A client that reconnects calls `log.read` from its last seen `seq`, then resumes the live stream; no state lives only in a client.

### Frontends

| Client | Stack | When |
| --- | --- | --- |
| TUI | ratatui; libghostty-vt for embedded terminal panes when shell output needs real VT rendering | Phase 5, first: proves the protocol fastest |
| Web | Proa on Axum, served by a client plugin; islands for the transcript and approvals | Later, optional |
| Native | GPUI, possibly through a React-style layer such as pumi (ADR in Phase 6) | Phase 6, second |

**One logic, two renderers (ADR 0045).** Panels are view trees from the daemon or a plugin, client behaviour belongs in `pdh-client`, and the TUI and GUI draw and take input. The controller and the Settings views are built; Providers & keys is still drawn by hand.

### Native client: what pumi offers

[pumi](https://github.com/pumi-dev/pumi) is a Rust workspace for running coding agents side by side, built on the same split PDH uses. Its server, `pumid`, owns sessions and terminals so they survive the window closing; the app draws the window and runs plugins written in TypeScript on Bun, rendered with React. Its renderer, `pumi-gpuix`, and its protocol, `pumi-ui-proto`, are Apache-2.0 like the server crates; the app and its plugins are GPL-3.0-or-later. Terminals take Ghostty-syntax config, plugins reload on save, and they are not sandboxed. It is very young: v0.47.0 shipped 30 Oct 2026, with about 100 commits and 14 stars at the time of writing.

| Option | What you get | Cost |
| --- | --- | --- |
| A. PDH client as a pumi plugin | Tabs, panes, Ghostty-backed terminals and agent status for free; PDH becomes one tab beside Claude Code or Codex | Depends on a fast-moving app with one main author; GPL app around your plugin; Bun in the client |
| B. Standalone app on `pumi-gpuix` + `pumi-ui-proto` | React/TS UI on GPUI with Apache-2.0 parts only; same view-tree idea as PDH's | You build the window shell yourself; renderer API may churn |
| C. Plain GPUI | All Rust, no JS runtime, fewest moving parts | Most UI code to write; slowest to iterate |

Leaning: A for the first native client, since it costs least and the daemon protocol keeps PDH independent of it; B if you want a standalone PDH app later. Re-check pumi's state when Phase 6 starts. Sources: [pumi README](https://github.com/pumi-dev/pumi), [How it fits together](https://github.com/pumi-dev/pumi/blob/main/docs/user/index.md).

### Plugin-contributed UI

Plugins cannot call any UI toolkit. A `ui-plugin` returns a declarative view tree that each frontend renders natively:

```json
{ "type": "panel", "title": "Cost", "children": [
  { "type": "stat", "label": "Tokens today", "value": "412k" },
  { "type": "list", "items": [ ... ] },
  { "type": "button", "label": "Reset", "command": "pdh.cost.reset" }
] }
```

v1 node types: `panel`, `text`, `markdown`, `stat`, `list`, `table`, `diff`, `terminal` (a stream id), `button` (bound to a command), `form`. Anything richer waits until a second frontend exists and shows what is shared.

## Self-extension: prompts, skills and Creator mode

PDH should be able to write, test and load its own plugins, the way dsh's Creator mode lets you inspect the runtime, test plugins in memory and combine them into new modes. Three pieces make that possible: the system prompt is assembled from plugins, knowledge about PDH lives in skills loaded on demand, and Creator mode is just a profile that adds a privileged set of dev tools.

### System prompt as plugins

- `prompt-section@1` is a collection service. Each provider returns sections with an id, an order key, a token estimate and text (persona, tool guidance, project rules, mode instructions).
- A `prompt-assembler` plugin orders sections, enforces a token budget (dropping lowest-priority optional sections first) and emits one `context.injected` event per section, so the log shows exactly which plugin put which words in front of the model.
- Swapping a persona or adding project rules is loading a plugin; the agent loop never owns prompt text.

### Skills instead of a giant system prompt

A `skill@1` collection service holds skills: a name, a one-line description, and a body (Markdown plus example files). Only the names and descriptions go into the system prompt; a `load_skill` tool pulls a body into context when the task needs it. That keeps everyday sessions small while Creator sessions can pull in deep material.

The core skill for self-extension is **`pdh-plugin-authoring`**, shipped with the WIT package and versioned with it:

- What a plugin is: manifest fields, the three hosts, capability rules.
- The WIT worlds in `pdh:core`, each with a minimal working example.
- How to scaffold, build, validate and test a plugin, with the exact commands.
- How services, events and the log work, and which topics to emit.
- Common failures and their fixes (world mismatch, missing capability, remount loops).

Because the skill is generated from the same WIT files and templates the build uses, a CI check fails if the skill drifts from the real interfaces.

### Creator mode

Creator mode is a patch on the coding profile (`profiles/patches/creator.toml`): the normal plugin set plus `pdh.creator`, which provides these tools:

| Tool | Does |
| --- | --- |
| `pdh_inspect` | List mounted plugins, services, providers, dependency graph, manifests and config |
| `pdh_log_query` | Search the session log (reuses the Phase 4 index) |
| `plugin_scaffold` | Create a plugin crate from the template for a chosen world |
| `plugin_build` | Build the component and report compiler errors back to the model |
| `plugin_trial` | Mount the build in a throwaway child kernel with mock services, run its tests, report events |
| `plugin_promote` | Install to the user plugin dir and hot-load it; requires approval |
| `plugin_rollback` | Restore the previous artifact by hash |
| `mode_save` | Save the current plugin set and config as a new profile (a "mode") |

The loop the model follows: inspect → scaffold → build (fix errors) → trial in a child kernel (fix failures) → ask for approval → promote → use the new capability in the same session. Optionally, run `pdh replay` on a recent session with the new plugin swapped in and show the diff before asking.

### Guardrails on self-modification

- Created plugins can only be WASM or process plugins. Native extensions and the kernel are out of reach.
- New plugins get a capability ceiling: no network and workspace-only filesystem unless the human widens it at promote time.
- Promoting, and any change to `policy@1`, `prompt-assembler` or `pdh.creator` itself, always requires human approval; policy cannot be set to auto-approve these.
- Every promote records the source tree hash, artifact hash and the session that produced it, so any plugin can be traced back to the conversation that wrote it.
- A failed mount or failing health check after promote rolls back automatically.
- `pdh --safe` boots with built-in plugins only, skipping everything user-installed or self-created.

## Daily driver: providers and agents

In PDH an **agent** is a named bundle, not a model: model + provider + prompt sections + tools + policy + budget. You pick an agent per session or per subagent, so a planner can run on Claude while workers run on a cheaper model through OpenRouter, and you can switch with `/agent` or `/model` mid-session without losing history.

### Providers

Each provider is a `model-provider` plugin; a `model-catalog@1` service lists every available model with its context window, tool and thinking support, and price, so budgets and routing have real numbers.

| Provider | Plugin approach | Auth |
| --- | --- | --- |
| Anthropic | `model-anthropic` (Messages API) | Console API key, or `claude setup-token` (bills Extra Usage); plan limits via model-claude-sdk (Agent SDK) |
| OpenRouter | `model-openai-compat` preset with OpenRouter headers and live model list | OpenRouter API key |
| Command Code | `model-openai-compat` preset against the Command Code Provider API (API key from your plan) | Command Code API key |
| AWS Bedrock | `model-bedrock` using the Converse / ConverseStream API, SigV4 signing | Standard AWS credential chain (profile, SSO, env) |
| Local | `model-openai-compat` preset for Ollama / LM Studio | None |

Credentials come from a `credentials@1` service backed by the OS keychain, never from plugin config files, and are never written to the log.

### External agents

Whole agent CLIs (Claude Code, Codex) run as out-of-process subagent plugins rather than model providers. Where an agent speaks the Agent Client Protocol (ACP), PDH talks ACP to it; otherwise it drives the CLI's headless mode. Their tool calls and messages are mapped into PDH log events, so a Claude Code subagent's work shows up in the same call tree as PDH's own. This and the model-claude-sdk provider are the two routes that use your Claude plan limits rather than Extra Usage; the provider keeps PDH's loop in charge, the subagent hands a whole task to Claude Code.

### Routing and fallback

A `router` plugin picks the provider for each request from the agent's model list, falls back on rate limits or outages, and records the reason as a `model.routed` event. Per-agent and per-session budgets (tokens and dollars) are enforced here, and the cost panel reads from the same events.

## Open decisions and risks

### Decisions to make before or during Phase 1

- [x] **Service objects in the kernel:** typed Rust traits behind `Arc<dyn Any>`, or everything as JSON-over-`call-service`? Decided: JSON at the kernel boundary for v1 (uniform logging, same path for WASM and process plugins), typed wrappers in a helper crate.
- [x] **Session store format:** the log *is* the session (rebuild state by folding events) vs. a separate snapshot store. Decided: fold the log, add snapshots only if load times hurt.
- [x] **Profile format:** TOML with patch files (dsh-style layering: built-in → profile → home → CLI `--patch`), or single file. Decided: layered, since it is cheap to add early.
- [x] **Sandbox backend for `exec` tools:** macOS `sandbox-exec` / Seatbelt profiles, Apple Containers, or Linux namespaces via a process plugin. Decided: Apple Containers on macOS first; Docker later for Linux and Windows, both as sandbox@1 providers.
- [x] **Project name and crate prefix.** "PDH" and `pdh-*` are final (decided Nov 3; no longer placeholders).

### Risks

| Risk | Impact | Mitigation |
| --- | --- | --- |
| WASI 0.3 guest toolchains are young | Binding churn or bugs in Rust guest async | Pin wasmtime and wasip3 versions; out-of-process lane as fallback |
| Remount storms when a core service is swapped | UI flicker, dropped in-flight calls | Debounce, reverse-order dispose, `aborted_by_reload` status, session state outside plugins |
| Kernel scope creep | Loses the "read it in an afternoon" property | Line budget in CLAUDE.md; any new kernel feature needs an ADR |
| Log volume (chain-of-thought, tool output) | Disk growth, slow replay | Blob store for large payloads, per-topic retention, compression on rotate |
| JSON boundary costs | Latency on hot paths like streaming tokens | Batch `model.chunk` events (e.g. every 50 ms); measure before optimizing |
| Plugin authoring friction (wasm toolchain) | Fewer plugins written | `cargo pdh new-plugin` template, process-plugin lane for quick hacks |

## Working with Claude Code

PDH was built in phases 0-10, each from one prompt that lived in `CLAUDE.md`. Those prompts are now removed; they survive in git history before commit b2aa811 (e.g. `git show 6e80457:CLAUDE.md`). This section records how each phase was run: one prompt opened a fresh Claude Code session in plan mode, which planned, had the plan reviewed, then built; the acceptance criteria were the definition of done.

**How a phase was run**

1. Commit this doc into the repo as `docs/design.md` so every session can read it.
2. Start Claude Code in plan mode, paste the phase prompt (from git history), and review the plan against the acceptance criteria.
3. Let it implement. Use a worktree per phase if you want to run review or a spike in parallel.
4. Before closing the phase, ask for an ADR in `docs/adr/` for any decision it made that the design doc did not.
5. Update `CLAUDE.md`'s "Status" section (and `ROADMAP.md`'s progress) and merge.

**Hooks worth adding in Phase 0:** a post-edit hook running `cargo check --workspace` (fast feedback), and a stop hook running `cargo nextest run` and `cargo clippy -- -D warnings`, so a session cannot end red.


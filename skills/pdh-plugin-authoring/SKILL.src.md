---
name: pdh-plugin-authoring
description: How PDH plugins work and how to write, build, trial and promote one (manifest, worlds, capabilities, events, common failures). Load before creating or changing a plugin.
---
<!-- generated-notice -->

# Writing PDH plugins

Everything in PDH except the kernel is a plugin. A plugin provides services
(versioned names like `tool@1`), may require or optionally use others, and
talks to the rest of the system only through its context: every event it
emits and every service call it makes is logged.

## Hosts

| Host | What | Use for |
| --- | --- | --- |
| WASM | A WASI 0.3 component built with `wit-bindgen`, sandboxed by wasmtime, capabilities denied unless granted | Almost everything; the only kind Creator builds |
| Process | Any executable speaking JSON-RPC 2.0 over stdio (one message per line), supervised and restarted on crash, optionally run in the sandbox | Plugins that need a language runtime or a host binary |
| Native | Rust inside the daemon | First-party infrastructure only (registry, session store, sandbox); not available to created plugins |

## The manifest (`pdh-plugin.toml`)

```toml
[plugin]
id = "pdh.tool.example"      # unique; dotted
version = "0.1.0"            # bumped at release from a .changes/ changeset (CLAUDE.md, Versions)
kind = "wasm"                # or "process" (then `command = [...]` instead of artifact/world)
artifact = "example.wasm"    # the built component, next to the manifest
world = "tool-plugin"        # one of the worlds below

[services]
provide = ["tool@1"]
require = []                 # mount waits until these have providers
optional = []                # callable if present; never blocks the mount

[capabilities]               # all denied unless listed
fs = []                      # "workspace:ro" | "workspace:rw"  (the workspace appears at /workspace)
                             # "dirs:ro": folders the profile grants in the slot's `dirs`, at /dirs/0, /dirs/1, ...
                             # "data:rw": the plugin's own folder at /data ($PDH_HOME/data/<id>, or the slot's `data`)
net = []                     # "host:port", "*" for any; also gates outgoing HTTP
net_public_only = false      # true: the host also refuses loopback/private/link-local addresses (SSRF guard, ADR 0028);
                             # judged on the resolved address, which the host then connects to. The profile entry's
                             # `private_net = true` lifts it for one plugin
env = []                     # globs of env var names the profile may grant
exec = false                 # may call exec@* / sandbox@* services
log = false                  # may read the session's events (host.read-log)

[config]
schema = "config.schema.json" # JSON Schema; config is validated before load

[limits]
fuel = 1000000000
memory_mb = 32
```

A plugin can only call services it lists in `require` or `optional`.

**Capability ceiling for plugins PDH builds itself:** at most
`fs = ["workspace:ro"]` (or `workspace:rw` when asked for), no `net`, no
`env`, no `exec`, no `log` and no `[events] subscribe` (`dirs:ro` and
`data:rw` are dropped too). Anything wider must be requested at promote
time as `widen {fs, net, env, exec, log, events}`, and the human sees it in
the approval prompt.

## Worlds

All worlds import the same `host` interface:

<!-- wit:interface:host -->

Shared types:

<!-- wit:interface:types -->

The worlds:

<!-- worlds -->

### tool-plugin: tools the agent can call

<!-- wit:interface:tool -->

<!-- template:tool-plugin:src/lib.rs -->

Tool names are dotted (`todo.count`). `input_schema` is a JSON Schema
string; `call.input` is JSON text. Write streamed output to the stream and
the final result to the future. `ToolResult::Ok` carries JSON text (a
string is fine), `Error`/`Denied` a message. To show the model images
(a screenshot, a chart), put them in an object output as
`"images": [{"media_type": "image/png", "data": "<base64>"}]`: the session
store moves them out of the text into image parts that follow the result,
and every model provider attaches them to it (see `plugins/tool-ui`).

Four spec flags ride in the input schema as `"x-pdh": {...}` (the host lifts
them out before the model sees the schema):
- `"requires_approval": true`: a human must approve every call, whatever
  the policy says (used by `git.push`, `plugin_promote`).
- `"untrusted": true`: the output is outside content (web pages, search
  results); the registry wraps it in `<untrusted source="...">` so the model
  treats it as data.
- `"catalog": true`: the registry appends the TypeScript declarations of
  the tools only a script can call, and names the direct tools a script
  may also call (used by `code.run`, ADR 0030/0031). With it offered, the
  registry's `script_only` globs (the code-mode patch: the reading tools)
  leave the direct list.
- `"callers": ["direct", "code"]`: who may call the tool, the model directly
  and/or a `code.run` script; `["direct"]` keeps it out of scripts.

A tool that needs a process (cargo, git, rg) declares `exec = true` and
`require = ["exec@1"]`, then calls `exec@1.run {cmd, call_id, timeout_s,
quiet, max_bytes}`; it gets back `{exit_code, stdout, stderr, truncated,
timed_out}` (sandboxed when the profile has a sandbox).

### prompt-plugin: sections of the system prompt

<!-- wit:interface:prompt-section -->

<!-- template:prompt-plugin:src/lib.rs -->

### ui-plugin: panels in every client

<!-- wit:interface:ui-contribution -->

<!-- template:ui-plugin:src/lib.rs -->

View tree nodes: `panel {title, children}`, `text`, `markdown`, `stat {label,
value}`, `list {items}`, `table {columns, rows}`, `diff`, `terminal {stream,
text}`, `button {label, command, args, open}`, `form {fields, submit,
submit_label, submit_on}`,
`timeline {lanes: [{label, spans: [{start_ms, end_ms, tone, label}]}],
total_ms}`, `entry {tag, tone, text, detail, indent, marker, meta}` (one
log row; `detail` shows when it is expanded), `toolbar {items: [{label,
command, args, on}]}` (toggle chips that run commands like buttons) and
`scroll {id, follow, children}` (ADR 0033: in a `main` view's top panel,
the nodes before it stay fixed and the region scrolls on its own; `follow:
"end"` keeps the newest rows in view until the user scrolls up; `id` keys
the scroll position; the TUI draws it inline) and `gauge {value, max,
tone, label, detail}` (ADR 0035: a meter, drawn as a bar; in the `prompt`
region the GUI draws it as a ring beside the model picker, `detail` as its
tooltip, e.g. `plugins/context`). Tones
are `user`, `context`, `model`, `tool`, `subagent` and `error`. Unknown
types render as a placeholder. Place a view with `[ui.views.<id>] region =
"right" | "bottom" | "status" | "main" | "prompt" | "settings"`; `main` views are tabs
beside the chat that replace the transcript (`plugins/trajectory`);
`prompt` holds one `gauge` for the prompt area; `settings` views are
sections of the Settings page, drawn from the daemon's global host (the
Skills section, `pdh.settings.skills`, is one; a form with `submit_on:
"change"` saves as it changes).

Every node also takes these attributes (ADR 0042): `id` (stable across
renders; keys client state and preview steps), `tone`, `tooltip`,
`disabled` (drawn dimmed, never runs), `confirm` (a question the client asks
before running the action) and `fallback` (a node drawn by clients that
don't know this node's type). Form fields are typed: `{name, label, value,
kind: text|multiline|number|toggle|select|secret|path, options: [{value,
label}], placeholder, help, required, error, id}`, a number also `step`,
`min` and `max` (for − and +; check what is typed yourself); the submit's args are
typed (numbers, booleans); `submit_on: "change"` makes toggles and selects
submit as they change (settings rows). Buttons, toolbar items and entries
take `open: {kind, ...}` with or without a `command`: `file {path, line}`,
`session {id}`, `view {plugin, view}`, `url {url}` (http/https),
`insert {text}` (into the composer), `copy {text}` and `login {id}` (an agent
CLI's own sign-in, by name: claude, codex or devin).

Layout and collections (ADR 0042 phase B): `row {children, align, wrap}`
(one line, stacks when narrow), `columns {children, weights}` (side by side
when there is room), `details {summary, open, children}` (collapsed
section; the client keeps it open or shut), `tabs {tabs: [{label, badge,
children}], selected}` (the client keeps the chosen tab; give it an `id`).
`table` takes `sortable` (headers sort client-side, numbers as numbers) and
rows that are either plain arrays or `{key, cells, command, args, open,
tone}` (a cell is text or a node); `table`, `list` and `scroll` take
`paging {total, more: {command, args, label}}` (the view shows a slice; More
runs the command). `entry` takes `actions: [{label, command, args, open,
tone, confirm}]`.

Content (ADR 0042 phase C): `code {lang, text, path, start_line}`
(highlighted; with `path` a line opens the file there; `lang` defaults to
the path's extension), `diff {text, path, hunk_actions: [{label, command,
tone, confirm}]}` (each hunk gets the actions; the command receives `{path,
hunk, header}`), `chart {kind: bar|line|sparkline, series: [{label, tone,
points: [[x, y]]}], x_label, y_label, stacked}` (x may be a label, e.g.
`["Mon", 3]`) and `icon {name}`. `icon` is also an attribute on buttons,
entries, stats, panel titles and tabs. Icons: check, x, warn, info, error,
play, pause, stop, file, folder, session, branch, merge, clock, gear,
search, link, plus, minus, star, bolt, bug, chart, task, archive, dot.

Patches: a plugin always returns whole trees; for a big view (4 KB and
up) the host logs a re-render as `ui.view.patched` ops against the last
one, addressed by `id`. Give the parts of a big, growing view stable ids
(its sections, and each row of a long list, e.g. `plugins/trajectory`'s
`s<n>` rows) so its updates patch small; without ids a change goes out
whole.
`plugins/ui-gallery`
draws every node and attribute (`fixtures/views/gallery.json`); copy from
it.

### command-plugin: slash commands and completions for the composer

<!-- wit:interface:commands -->

<!-- template:command-plugin:src/lib.rs -->

`run` returns what the client should do: `{submit: text}` sends a message,
`{insert: text}` fills the composer, `{note: markdown}` shows a note, and
`{action: {kind, ...}}` asks for something a person could do (`new {title}`,
`fork {turn}`, `rename {title}`, `agent {name}`, `model {provider, model}`,
`cancel`, `copy {text}`, `clear`, `panel {open}`). Commands never act on
their own. Grant `fs = ["workspace:ro"]` to complete file names (the
workspace is `/workspace`).

### service-plugin: any service with JSON methods

<!-- wit:interface:service -->

<!-- template:service-plugin:src/lib.rs -->

The host provides the component under every name in `[services] provide`
and passes each `call(method, args)` through; the guest owns the method
names. Use it for a service no other world fits (`compactor@1` is one:
`plugins/compactor`). Keep no state in the instance; read what you need
from other services on each call.

To react to bus events, list topic globs under `[events] subscribe` in the
manifest. Each arrives as `call("event", {seq, ts, topic, source,
payload})`, live and in log order (never your own), and what you emit while
handling it is caused by it (`plugins/hooks` follows
`session.turn.finished`). `host.call-service-all` reaches every provider of
a collection such as `prompt-section@1`, and `host.call-service-at` one of
them by its index in that list (`plugins/router`).

With `log = true`, `host.read-log(after, topics)` returns the session's
events since a seq, including everything emitted before the call; keep a
fold of them as a cache and pass the returned `last` next time
(`plugins/session-store`). `host.emit-caused` returns the new event's seq,
to link later events to it.

Live events can arrive after the plugin that caused them has moved on: the
loop may already have sent its next model request when your handler runs.
When a decision has to land before someone's next step, have that caller
call you instead (an `optional` service in its manifest, called at each
step) and fold what the log gained since the last call with `read-log`
there. Mark each action you emit with the seq that caused it, so a refold
after a reload or resume never acts twice. `plugins/codemax-guard` works
this way: the loop calls its `check` before each model request, and it
also provides `tool@1` for the tools it offers only in some states.

`host.session-info` gives the session id,
the local UTC offset (WASI has no time zone) and the workspace's host path;
tools taking a `path` call `pdh_guest::paths::localize` so absolute paths
into the workspace work and others get an error that says where the tools
reach.

### policy-plugin: allow, deny or ask for each tool call

<!-- wit:interface:policy -->

<!-- template:policy-plugin:src/lib.rs -->

Changing `policy@1` always needs a human's approval.

### model-plugin: a model provider

<!-- wit:interface:model-provider -->

<!-- template:model-plugin:src/lib.rs -->

### loop-plugin: the agent loop

<!-- wit:interface:agent-loop -->

<!-- template:loop-plugin:src/lib.rs -->

## Files of a WASM plugin

<!-- template:tool-plugin:Cargo.toml -->

<!-- template:tool-plugin:pdh-plugin.toml -->

<!-- template:tool-plugin:config.schema.json -->

## Building and testing

**In Creator mode** (the tools do the steps; you supply the code):

1. Optional: `pdh_inspect` to see what is mounted and which services exist.
2. `plugin_scaffold {name, world}`: creates the plugin from the template above and returns its files.
3. `plugin_build {name, files: {"src/lib.rs": "..."}}`: writes the files and builds. On errors it returns `{file, line, message}` items; fix and build again.
4. `plugin_trial {build_id, tests: [{tool, input}]}`: mounts the build in a throwaway child kernel with mock services, runs its health check (tool specs, prompt sections or views) and the test calls. Fix until it passes.
   For a ui-plugin, tests may be previews: `{preview: {view?, steps, expect_contains?}}`; every step must pass and the text render must contain `expect_contains`.
4a. A ui-plugin: `plugin_preview {build_id, view?, events?, steps?, width?}` before promoting. It returns per view the tree, lint `problems` (unknown types without a `fallback`, duplicate ids, buttons that do nothing, selects without options, …), a `text` render and, when a GUI is attached, a PNG you see as an image. `steps` drive it like a user: `{click: id}`, `{type: {id, text}}`, `{toggle: id}`, `{select: {id, value}}`, `{submit: id}`, `{event: {topic, payload}}`, `{capture: label}`; `confirm`s are answered yes and `open`s recorded, not performed. Fix every problem, then promote.
5. `plugin_promote {build_id, slot}`: needs a passing trial and a human's approval; installs the plugin, mounts it in this session, health-checks it, and rolls back on failure. Then use it.
6. `mode_save {name}` saves the current setup as a profile.

**In the repo:**

```sh
cargo pdh new-plugin <name> --world <world>   # scaffold into plugins/<name>
just plugins                                  # build every plugin into plugins-dist/
pdh ui preview plugins-dist/<name> [--steps steps.json] [--width 80] [--png out.png]   # a UI plugin's lint + text render
cargo nextest run --workspace                 # host tests (they build plugins themselves)
```

Names are kebab-case (`[a-z][a-z0-9-]*`). The crate builds for
`wasm32-wasip2`; `wit-bindgen` generates the bindings from the WIT at
compile time.

## Services, events and the log

- Call services with `host::call_service(service, method, args_json)`. The
  common ones: `tool-registry@1` (`specs`, `dispatch`), `session-store@1`
  (`messages`), `model@1` (`complete`), `prompt@1` (`assemble`), `skill@1`
  (`list`, `get`), `exec@1` (`run`, needs `exec`), `sandbox@1`.
- Emit events with `host::emit(topic, payload_json)`. Every event is written
  to the session log before anyone sees it. Topics are dotted; use your own
  prefix (`todo.counted`) and keep payloads small (big ones go to the blob
  store automatically). Secrets are redacted on the way in.
- Tool calls are logged by the registry as `tool.call.requested` →
  `policy` → (`approval.*`) → `started` → `output`* → `finished`; your
  streamed output becomes `tool.call.output`.
- Prompt sections become `context.injected {kind: "prompt_section"}`;
  loaded skills `context.injected {kind: "skill"}`.

## Common failures

| Symptom | Cause | Fix |
| --- | --- | --- |
| `component does not export world X` | `world` in the manifest differs from the `world:` in `wit_bindgen::generate!` | Make them the same |
| `capability ... not allowed` / file reads fail | The manifest doesn't grant it (`fs`, `net`, `env`) | Add the capability; for created plugins, stay within the ceiling or ask at promote |
| `call-service: X is not required or optional` | Calling a service the manifest doesn't list | Add it to `require` or `optional` |
| Plugin stuck `pending` | A `require`d service has no provider | Use `optional` if you can work without it |
| Remount loop | Two plugins require each other, or a plugin replaces a provider it depends on | Break the cycle; depend on the narrower service |
| `trial failed: wasm trap` | A panic (`unwrap`, index out of bounds) in your code | Return errors instead; the trial shows where |
| `out of fuel` | An unbounded loop | Bound it or raise `[limits] fuel` |
| A cancelled turn loses UI plugin state | The instance was discarded mid-call | Keep state derivable from events (it is replayed on mount) |

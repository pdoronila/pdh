# 0015: A general service world, and moving native plugins to WASM

Status: accepted (2026-11-18)

## Context

The design (docs/design.md, Plugin model) says WASM is the default plugin format, process plugins are the escape hatch, and native extensions are "reserved for the few things that need host access". In practice nine native plugins in `pdh-native` and six more in `pdh-daemon` and other crates provide agent behavior. Several of them need no host access at all; they are native only because no WIT world fit their service.

Every kernel service is already `call(method, json) -> json` (`ServiceObj`). Each WIT world so far wraps one service with typed functions. Adding a world per service would grow the WIT, host adapters, templates and skill each time.

## Decisions

1. **A `service-plugin` world** (`pdh:core/service`) with one export:
   `call: async func(method: string, args: json) -> result<json, string>`.
   The host provides the component under every name in the manifest's `[services] provide` and passes calls through unchanged. The guest owns its method names. It is async, so a service can call other services through `host.call-service`.
2. **Typed worlds stay** where the shape matters: streams (`model-provider`, `tool`), host pumps (`ui-contribution`) or a decision type (`policy`). `service-plugin` is for JSON-method services.
3. **Service plugins keep no state in the instance.** A reload or a cancelled call discards the instance (ADR 0005). Anything they need comes from the log through another service on each call. A cache is fine when losing it only repeats work, such as the prompt assembler's fingerprint.
4. **The compactor is the first move.** `pdh.compactor.summarize` and `pdh.compactor.truncate` (native) become one WASM plugin, `plugins/compactor`, with `strategy = "summarize" | "truncate"` in config. The profile names `native = "compactor-*"` are gone; profiles use `wasm = "../plugins-dist/compactor"`.
   - **What it used to hold:** the native compactor watched `model.response` to remember the last input-token count and model. `session-store@1.view` now returns that as `last_response {input_tokens, provider, model}`, folded from the log and cleared by `context.compacted`. The value is in log order, so a compaction's own summary request no longer races the reset.
5. **The prompt assembler is the second.** `native = "prompt-assembler"` becomes the WASM `plugins/prompt-assembler` (still `pdh.prompt-assembler`, providing `prompt@1`).
   - **Reaching every section provider:** a guest's `call-service` reaches one provider. The host interface gains `call-service-all(service, method, args) -> list<result<json, string>>`, which calls every provider of a collection in registration order, under the same `require`/`optional` and exec rules.
   - **The workspace:** sections get `{workspace: "/workspace"}`, the path WASM plugins see, instead of the host path. No section read it.
   - **Logging only changes:** the fingerprint of the last prompt lives in the instance. After a reload the sections are logged once more.
   - **The built-in profile layer** no longer lists the prompt slot (a WASM path needs a `plugins-dist`). After composing, a profile with no prompt slot gets `prompt-assembler` from the `plugins-dist` its other WASM plugins come from.
6. **Old profiles keep loading.** Reading or composing a profile rewrites the moved native names (`compactor-summarize`, `compactor-truncate`, `prompt-assembler`) to the WASM plugin next to the profile's other `plugins-dist` plugins. This matters most for the profile snapshots that resumed sessions keep, which a self-upgrade resumes.
7. **Creator can scaffold `service-plugin`s.** A service plugin can provide any service name, including single-provider slots such as `session-store@1`. That is safe only because every promote is guarded and needs a human (ADR 0009). That rule must not loosen for this world.

## What stays native, and why

| Plugin | Why it is native today | Next step |
|---|---|---|
| `tool-registry` | On every tool call; waits for approvals | Stays (the dispatch path the log depends on) |
| `session-store` | Reads the session file and the bus directly | Stays until a host `log.read` import exists |
| `host-exec`, `sandbox-exec` | Spawn processes, drive containers | Stay (host access) |
| `credentials` | OS keychain | Stays (host access) |
| `router`, `budget-ledger`, `catalog` | Proxy `model@1` streams; read the log | `router` needs a streaming passthrough; candidates after one exists |
| `skills` | Reads skill files from disk | Candidate with `fs = ["workspace:ro"]` plus a skills-dir grant |
| ~~`prompt-assembler`~~ | Moved (decision 5) | |
| ~~`compactor-*`~~ | Moved (decision 4) | |
| `hooks` | Runs shell commands on bus events | Needs event subscriptions in `service-plugin` |
| `subagent`, `selfhost`, `driver` | Create kernels, worktrees, daemons | Stay (host access) |
| `creator`, `otel-exporter` | Build plugins, export OTLP | Stay (host access) |

## Consequences

- One more world. Its adapter is about 40 lines. The template, `cargo pdh new-plugin --world service-plugin`, the generated skill and CI cover it like the others.
- A service-plugin's contract is only as typed as its JSON. Each plugin documents its methods in its module docs, as native plugins already do.
- `compactor@1` can now be hot-reloaded and swapped, and Creator can build one.

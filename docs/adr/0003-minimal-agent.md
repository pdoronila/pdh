# 0003: Minimal agent

Status: accepted (Phase 3, 2026-11-03)

## Context

Phase 3 builds a working agent entirely from plugins: model providers, a
loop, tools, policy, a tool-registry, a session store and `pdh run`. Several
constraints in the existing platform forced decisions the design doc doesn't
make.

## Decisions

1. **Service contracts are JSON at the kernel boundary.**
   - **Message JSON:** `{role: system|user|assistant|tool, content: [{type:text,text} | {type:image,blob,media_type} | {type:tool_call,call_id,name,input} | {type:tool_result,call_id,output,is_error}]}`.
   - **`model@1.complete {messages, tools, model?, params?}`** returns `{text, thinking, tool_calls, usage, stop}`. The provider adapter logs `model.request`, every `model.chunk` (batching is Phase 4) and `model.response {usage, latency_ms, stop}`.
   - **`policy@1.decide {call}`** returns `{decision: allow|deny|ask, reason}`.
   - **`tool-registry@1`:** `specs`, and `dispatch {call_id, name, input, cause?}` returning `{status, output|message}`.
   - **`session-store@1.messages`** returns the transcript.
   - **`exec@1.run {cmd, call_id, cause, timeout_s}`** returns `{exit_code, timed_out, output}`.
   - **`agent-loop@1.run_turn {session_id, input}`** returns `{text, steps}`.

2. **Tool-call lifecycle.**
   - **Records:** `tool.call.requested` → `tool.call.policy` → (`tool.call.approval.requested` → `tool.call.approval.resolved`) → `tool.call.started` → `tool.call.output`* → `tool.call.finished {status: ok|error|denied|aborted_by_reload}` → `context.injected` (direct calls only: a nested call made by a `code.run` script has none, its result goes to the script; ADR 0030). All share a `call_id`.
   - **Causes form a tree, not a chain:** output chunks and `finished` both hang off `started`.
   - **Approvals:** answered by a UI emitting `tool.call.approval.resolved` (caused by the request), and the registry continues from that event. To make that possible, `Kernel::emit_caused` was added.

3. **WIT edits.**
   - `content-part` gains `tool-call` and `tool-result(tool-result-part)`, so history with tool use crosses the WIT boundary.
   - A model plugin emits `chunk::tool-call-delta` carrying one *complete* call (`{call_id,name,input}`), assembling provider deltas itself.

4. **`exec@1` instead of shell in WASM.**
   - WASI can't spawn processes, so `tool-shell` (WASM) calls the native `host-exec` provider.
   - Only guests with `exec = true` may call `exec@*` / `sandbox@*`, and the host checks this in `call-service`.
   - **There is no sandbox yet:** the profiles put `shell.*` behind `ask`. Phase 6 swaps `host-exec` for `sandbox@1` without changing `tool-shell`.

5. **The host forwards the caller's `cause` into nested calls.** While a tool runs, the WASM host remembers the call's `cause` (`tool.call.started`) and adds it to nested `call-service` args that don't set one. That's how shell output links back to its call without putting `cause` into the WIT.

6. **Outbound HTTP.**
   - `wasmtime-wasi-http` (p2 and p3) is linked for every plugin. A hook checks each request's authority against the manifest's `net` rules, which now match host names as well as IPs.
   - Guests use `wasip3`'s HTTP client, through the shared `plugins/pdh-guest` helpers (POST plus SSE).

7. **Secrets via env grants.**
   - The manifest's `[capabilities] env` is a ceiling of name globs, and the profile entry's `env` is the actual grant.
   - Values are read from the daemon's environment at load and never logged. Phase 4 adds redaction, and Phase 9 adds `credentials@1`.
   - Tests use a harmless `PDH_TEST_API_KEY` from `.cargo/config.toml`, because the workspace forbids `unsafe` and so tests can't call `set_var`.

8. **Tool names on the wire.** OpenAI and Anthropic only allow `[a-zA-Z0-9_-]`, so `.` is sent as `__` and decoded on the way back. PDH tool names stay dotted (`fs.read`).

9. **Sessions fold the log.**
   - `session-store` re-reads the session file on every mount, flushing through its `Kernel` handle first, then follows a `*` subscription. It drains that subscription synchronously on each query, so an event emitted just before a query is always seen, and a gap means it re-reads the file.
   - The loop keeps no state between steps, so swapping the model or the loop mid-session loses nothing.
   - **Kernel change:** `KernelBuilder::resume(true)` continues an existing log in a new process.

10. **`pdh run` is an in-process session.**
    - A profile is a list of slots (`wasm` / `process` / `native` + `config` + `env`), with paths relative to the profile file.
    - The daemon mounts a `pdh.driver` plugin that needs `agent-loop@1`, renders the transcript from bus events and answers approvals.
    - **Profile watching:** while running, it watches the profile file. A changed slot is loaded and swapped with `Kernel::replace`, logged as `plugin.reloaded {slot, previous, plugin}`. This is the mid-session model swap.
    - Artifact hot reload stays in the WASM host's `Reloader`. The daemon doesn't watch plugin directories yet (Phase 5).

11. **Minimal process host.**
    - **Protocol:** JSON-RPC 2.0 lines on stdio. The host sends `initialize`, then `service.call`. The plugin sends `host.emit`, `host.log` and `host.call_service`, the last limited to services declared in the manifest.
    - **Trust:** process plugins are trusted and unsandboxed; they inherit the daemon's environment.
    - **Lifecycle:** one process per mount, killed on dispose. In-flight calls end `aborted_by_reload` or "process plugin exited". Supervision and restart are Phase 6.

12. **model-claude-sdk is propose-only.**
    - `claude -p` runs with `--tools ""` and only PDH's MCP server, which lives inside the plugin process.
    - When Claude calls a tool, the plugin returns the call to PDH and holds the MCP request open. The next `complete` carries PDH's result, which answers the held request.
    - One `claude` process lasts a session. It restarts, seeded with the transcript, when histories diverge.
    - It identifies as PDH. The README records the Help Center position as of Oct 7, 2026 (plan limits apply) and says to re-check it.

## Deferred

Batching `model.chunk` and redacting secrets in the log (Phase 4). A daemon
protocol and watching plugin directories in `pdh run` (Phase 5). Process
supervision, restart and the sandbox (Phase 6). Prompt sections (Phase 7).

# 0030: Code mode: `code.run` runs a short JS script whose tool calls go through the registry

Status: proposed (2026-11-26). Builds on ADR 0015 (service plugins, `call-service`, caused emits), 0005 (discarded instances), 0025 and 0029 (codemax, the guard). Phase 0 (the engine benchmark) is done: [0030-code-mode-bench.md](0030-code-mode-bench.md).

## Context
- **Code mode.** Instead of one tool call per model step, the model writes one short JavaScript script that calls several PDH tools, in parallel or chained, and only the script's final value goes back to the model. Intermediate results (a large file read only to count lines, a search whose hits feed the next read) never enter the context.
- **Prior art.**
  - **Claude Code Code Mode** ([docs](https://code.claude.com/docs/en/code-mode)): a REPL tool. Each tool call the code makes still goes through the deny/ask rules and `PreToolUse` hooks. The auto-mode classifier reviews the code, not each call, and can't see runtime values. An `ask` rule on the REPL tool approves the code first. At a per-call prompt, "No" stops the script and "No with comment" refuses just that call. The code is collapsed in the transcript. Scripts time out after 10 minutes.
  - **OpenCode `@opencode/codemode`** ([README](https://github.com/anomalyco/opencode/blob/dev/packages/codemode/README.md)): an interpreter for a JS subset with no fs, network, timers or imports; the world is reachable only through a tool catalog. Calls are keyed `<runId>:<callId>`. Before/after hooks wrap each call, and a failing before-hook denies it. Limits are `timeoutMs`, `maxToolCalls` and `maxOutputBytes`. The result lists `toolCalls` even when the script fails, and diagnostics have kinds (`UnknownTool`, `ToolFailure`, `TimeoutExceeded`, ...).
  - **Anthropic programmatic tool calling** ([docs](https://platform.claude.com/docs/en/agents-and-tools/tool-use/programmatic-tool-calling)): a tool's `allowed_callers` is `["direct"]`, `["code_execution_20260120"]` or both. That is presentation only, **not a security boundary**. A `tool_use` made from code carries `caller` with the parent's `tool_id`; intermediate results stay out of the context; each pending call waits about 4 minutes.
  - **Cloudflare Code Mode** ([blog](https://blog.cloudflare.com/code-mode)): MCP tools exposed as a TypeScript API. Models write code better than tool-call tokens, and chaining in code skips copying each result through the model.
- **What PDH already has.**
  - `tool-registry@1.dispatch` (`crates/pdh-native/src/registry.rs`) takes a `cause`, and runs policy, hooks, the approval wait and the `tool.call.*` lifecycle for every call.
  - The WASM host forwards the current call's `cause` into nested `call-service` calls (`crates/pdh-wasm-host/src/state.rs`), so what a tool does hangs off its `tool.call.started`.
  - The registry's `Unfinished` guard logs a dropped call as cancelled; `CallSlot` (`crates/pdh-wasm-host/src/runtime.rs`) discards an instance abandoned mid-call (ADR 0005).
  - The kernel rejects only `require` cycles; `proc-plugins/agent-cli` already has `optional = ["tool-registry@1", ...]`, so a tool provider calling back into the registry is allowed.
  - `pdh log tree` builds its tree from `cause`; `codemax-guard` and the trajectory fold read `tool.call.*` from the log.
- **The snag.** WIT `tool.specs` and `prompt-section.sections` are sync (`crates/pdh-wit/wit/core.wit`), so a plugin can't call the registry to fetch the catalog when its specs are asked for. Decision 2 moves the catalog fill-in into the registry for this reason.

## Decisions
1. **JavaScript, run by QuickJS inside a WASM tool plugin.**
   - **Language:** JavaScript. Models write it well, and TypeScript appears only as type declarations in the description (decision 2); scripts are not compiled.
   - **Where:** a new WASI 0.3 tool plugin, `plugins/code-mode`. Its sandbox is what every WASM plugin gets: wasm fuel, a memory limit, and default-deny capabilities. Its manifest grants no `fs`, `net`, `env` or `exec`; it reaches the world only through `tool-registry@1` (decision 3).
   - **What a script sees:** only `tools.*` and a captured `console.log`. No `Date`, no `Math.random` entropy, no timers, no `fetch`, no `import`. The context is built without those intrinsics, and the engine has no module loader.
   - **Engine, measured** (Phase 0, Apple M4, wasmtime 50.0.1 with PDH's engine config; details and commands in [the bench](0030-code-mode-bench.md)):

     | Engine | .wasm (release / `-Oz`) | Compile | Cold instantiate + first script | Warm script | Fuel, first / warm |
     | --- | --- | --- | --- | --- | --- |
     | QuickJS (`rquickjs` 0.14.0) | 826 KB / 735 KB | 103 ms | 0.22 ms | 0.068 ms | 3.1 M / 1.0 M |
     | Boa (`boa_engine` 0.22.0) | 4.06 MB / 3.46 MB | 366 ms | 0.49 ms | 0.246 ms | 5.6 M / 3.1 M |

     Both build for the repo's `wasm32-wasip2` target and run the same script (`async`, `Promise.all`, a chained call, `JSON.stringify`). The rule was: QuickJS if it builds and cold start is under 50 ms, else Boa under 150 ms. **QuickJS is chosen** (0.22 ms). It is also a fifth of Boa's size, about 3.6x faster warm, and has a periodic interrupt callback, which Boa lacks. Boa stays the fallback if the C toolchain becomes a burden. Javy was not measured (not installed); it is QuickJS too.
   - **The C toolchain:** `rquickjs-sys` compiles QuickJS's C sources with wasi-sdk, and its `build.rs` downloads wasi-sdk 24 with `curl` unless `WASI_SDK` is set. The plugin build must set `WASI_SDK` to a pinned, checksummed SDK (fetched once by a script) so `just plugins` stays offline and reproducible.
   - **Stopping a script:** QuickJS's interrupt handler checks the step count and a deadline read from the plugin's monotonic clock, which the script can't see (approval waits extend it, decision 5). Fuel is the backstop if the handler is never reached.
2. **The tool surface: `code.run` beside the direct tools.**
   - **The tool:** `code.run {script, timeout_s?}`. It sits beside the direct tools and does not replace them. The code mode switch (decision 7) only adds `code.run` and a prompt hint ("batch independent reads, filter big outputs").
   - **Calling tools:** `await tools.fs.read({path})`. Dots in a tool name nest; other characters use brackets (`tools["web-search"]({...})`).
   - **The catalog:** `code.run`'s spec carries `x-pdh.catalog: true`. The registry (in `pdh-native`, not the kernel) fills its description with compact TypeScript declarations generated from the callable tools' input schemas, e.g. `fs.read(i:{path:string,offset?:number}):Promise<any>`. This sidesteps the sync `specs` snag: the plugin never needs the catalog itself.
   - **What a script may call:** a tool is callable from scripts iff it is in the agent's allowlist, AND it matches the code-mode config's `callable` globs (default `*`), AND its spec doesn't say `x-pdh.callers = ["direct"]`. Always excluded: `code.run` itself, guarded (`requires_approval`) tools, `agent.run`, `plan.submit`, `codemax.*` and `self.*`.
   - **Enforced, not presented:** the registry refuses a nested call to a tool that isn't callable, unlike `allowed_callers`, which only shapes what the model is offered.
3. **Nested calls go through the normal path.**
   - The plugin calls `tool-registry@1.dispatch {call_id: "<parent>:<n>", name, input, cause, parent}` through `call-service`. Policy, hooks, the full lifecycle, untrusted-content marking and replay work unchanged.
   - `cause` defaults to `code.run`'s `tool.call.started` seq (the host already forwards it), so `pdh log tree` nests nested calls under the script for free.
   - The registry adds `parent` (the `code.run` call id) to `tool.call.requested` and `tool.call.approval.requested`, `approval_ms` to a nested call's dispatch result (decision 5), and a `callable` method that answers whether a name may be called from a script.
   - **Kernel changes: none.** The plugin lists `optional = ["tool-registry@1"]`, which is not a `require` cycle; the kernel rules in CLAUDE.md hold.
4. **Approvals are per call.**
   - `code.run` itself is allowed by default in ask mode: a script acts only through nested calls, and each one is decided on its own.
   - A nested call that needs approval pauses the script: its `await` stays pending on the registry's oneshot until the human answers.
   - The approval shows the call and its input plus "from script `<first line>`", with the whole script expandable.
   - **Deny** rejects that call's promise (`ToolDenied`); the script may catch it and continue. **Deny and stop** ends the script.
   - No whole-script pre-approval by default: reviewing a script can't see the values it will pass at run time. Users who want it add `{tool = "code.run", action = "ask"}`. That rule has no effect in auto mode, which drops `ask` rules (`policy` in `crates/pdh-daemon/src/mode.rs`); approving scripts in auto mode would need a guarded, always-ask mechanism, which is out of scope here, so such users stay in ask mode.
   - **Auto mode** follows each nested call's policy.
   - **Plan mode:** `code.run` joins `PLAN_ALLOWED` (`crates/pdh-daemon/src/mode.rs`); the catalog is filtered to plan-allowed tools, and each nested call still meets the plan policy's `* -> deny`.
5. **Limits and failure.**
   - **Code-mode config:** `timeout_s` 120 (max 600; time spent waiting for an approval doesn't count, see below), `max_calls` 50, `parallel` 8 (a semaphore in the plugin), `max_output_bytes` 32 KB (value plus logs, cut with a marker; the full value goes to the blob store through the normal finished payload). Fuel and memory come from the manifest's `[limits]`.
   - **Approval time and the deadline:** the plugin's monotonic clock can't tell an approval wait from work, so the registry reports it: a nested call's dispatch result carries `approval_ms`, the time between its `tool.call.approval.requested` and `.resolved` (0 if none). When the call returns, the plugin extends its deadline by that amount. While an approval is pending, the interrupt handler can't fire on the deadline: the engine is idle awaiting the host, and the handler (with its step counter) runs only while JS executes.
   - **Result shape, always:** `{ok, value | error {kind, message, line}, logs, truncated, calls: [{call_id, name, status}]}`.
   - A failing nested call rejects its promise with `{status, message}`. An uncaught throw gives `ok: false` with the error and the partial results.
   - **Cancellation:** Esc drops the loop's dispatch future, which drops the plugin's invoke, which drops its in-flight nested dispatches; each one's `Unfinished` logs it cancelled. That needs a test, not a new mechanism.
6. **Codemax and evals.**
   - `codemax-guard` sees nested calls in the log, so `repeat`, `churn` and `same_failure` count them. `error_streak` treats one `code.run` (all its nested errors) as one entry, so a script that probes three missing files isn't a streak.
   - New eval tasks `codemode-*` on the same fixture with code mode on and off, recording turns, tokens and wall time (`[task.code_mode] compare = true`), and a golden for the nested call tree that checks the `cause`/`parent` shape.
   - Eval files change in their own reviewed commit, never in the gated commit.
7. **UI and settings.**
   - **Client fold:** `pdh-client`'s `ToolCall` (`crates/pdh-client/src/transcript.rs`) gains `children`; a `tool.call.requested` with `parent` nests under its parent.
   - **GUI** (`tool_view` in `clients/gui/src/transcript.rs`): a `code.run` row collapses to "script · N calls"; expanded, it shows the script as a JS code block and the nested calls, each collapsible. Approvals show their parent script. The TUI and the trajectory fold the same way.
   - **Settings:** a Code mode switch per profile and per session (header chip, `/codemode`, `pdh run --code-mode`), stored in `settings.toml`, off by default, mounted as the patch `profiles/patches/code-mode.toml`.

## Consequences
- **No kernel or WIT change.** The registry (`pdh-native`) gains `parent`, `approval_ms`, `callable`, the refusal and the catalog fill-in; the rest is a new plugin, a patch profile, client folds and settings.
- **Engine size per session.** Each session that mounts `code-mode` has its own instance: about 0.7-0.8 MB of code (shared compiled module, cached on disk) and a QuickJS heap capped by the manifest's memory limit. Instantiation itself is cheap (0.02 ms measured).
- **A C toolchain in the plugin build.** QuickJS needs wasi-sdk; the build pins it through `WASI_SDK` (decision 1) instead of letting `rquickjs-sys` download one. If that turns out costly, Boa is the measured, pure-Rust fallback, at about 5x the size; in the bench it used about 1.8x the fuel on the first script (5.61 M vs 3.10 M) and 3x warm (3.07 M vs 1.01 M), and took about 2.2x the time on the first script (0.44 vs 0.20 ms) and 3.6x warm (0.246 vs 0.068 ms).
- **Async host calls are unproven.** The bench used a sync stub. Phase 2 must drive `rquickjs` futures (its `futures` feature builds for `wasm32-wasip2`) under wit-bindgen's WASI 0.3 executor, with `Promise.all` over pending registry calls.
- **Fuel needs tuning.** The bench script used about 3 M fuel of the 10 G default; a script that loops over large outputs uses far more. The interrupt handler's step count and deadline should end runaway scripts first, with clear errors; fuel exhaustion is a trap that loses the partial result.
- **Script quality on other models.** Claude writes these scripts well; smaller or non-Claude models may write worse ones, or fail on the TS declarations. Code mode is off by default, and the `codemode-*` evals measure on vs off per model.
- **`claude-plan` needs no change.** It exposes `code.run` over MCP like any other tool; `proc-plugins/model-claude-sdk` is untouched.
- **Replay.** `code.run` replays from its recorded result, and its nested calls are marked consumed, so a replay doesn't re-run them (Phase 6).
- **Secrets can flow between calls inside a script** without the model seeing them (one call's output becomes another's input). Redaction still applies to every logged event, nested ones included, and each nested call is still decided by policy.
- **The sync specs snag stays.** The catalog lives in the registry because `tool.specs` can't call out. If the WIT ever gets async specs, the fill-in could move into the plugin.

## Phases

| Phase | Delivers | Done when |
| --- | --- | --- |
| 0 | Engine spike and benchmark | Numbers in the ADR; engine chosen |
| 1 | Registry: parent on dispatch and its events, approval_ms in the nested dispatch result, callable method, refusing non-callable nested calls, x-pdh.catalog description fill-in with the TS declaration generator (pdh-native) | Native registry tests: nested lifecycle carries parent and cause; approval_ms matches the approval wait; non-callable refused; declaration snapshot test |
| 2 | plugins/code-mode (tool-plugin, engine, tools.* bridge, limits, result shape) | wasm-host test with mock tools: chained and Promise.all calls, parallel cap, timeout, max_calls, throw with partial results, rejected promise caught, no Date/fs/fetch |
| 3 | Policy, approvals, cancellation and plan mode: PLAN_ALLOWED plus catalog filter, approval payload with parent, deny-vs-stop | Daemon test on the mock profile: an ask pauses the script and resumes on approval; cancel mid-script logs cancelled for every in-flight nested call; plan mode refuses a nested edit |
| 4 | Client fold (children), GUI and TUI rendering, trajectory | pdh-client fold unit tests (backlog plus live overlap); GPUI test for the nested rows; ui.screenshot before/after |
| 5 | Settings switch and patch, --code-mode, /codemode, prompt hint; codemax error_streak grouping | Settings tests; guard fold test with a nested-call fixture |
| 6 | Replay: code.run replays from its recorded result; nested calls marked consumed | pdh replay last on a code-mode session shows no divergence |
| 7 | Evals (separate reviewed commit): codemode-* on/off tasks plus nested-tree golden, baseline re-recorded | pdh eval run --task 'codemode-*' reports on/off turns, tokens and time; golden passes |

Phase 0 through phase 3 are done (the ADR and its bench for phase 0; the native registry tests for phase 1; plugins/code-mode, the `spec_json` lift of `catalog` and `callers`, and the wasm-host `code_mode` tests for phase 2). Phase 3: `code.run` joins `PLAN_ALLOWED`, and plan mode sets the registry's `mode_callable` to it (ask and auto clear it), so one check in `catalog::callable` filters the catalog and refuses nested calls ("can't be called from a script in this mode"); a nested call's `tool.call.approval.requested` carries the parent's `script` while the parent is in flight (with duplicate dispatches under the parent's call id running, the oldest one's script: a later duplicate can't have started the running script); deny-vs-stop is `ApprovalRespond.stop` → `Session::respond_and_stop` → `{approved: false, stop: true}` on `tool.call.approval.resolved` → a `denied` result with `stop: true` → the script ends with error kind `stopped`, its other in-flight calls dropped and logged cancelled; `approval.respond` with `approved: true` and `stop: true` is rejected with `INVALID_PARAMS`. Tested by the registry, mode and wasm-host `code_mode` tests, and the daemon test on the mock profile (`crates/pdh-daemon/tests/code_mode.rs`): an ask pauses the script and resumes it, a deny is caught while deny-and-stop ends the script, cancelling the turn logs every nested call and `code.run` cancelled, and plan mode refuses a nested write and leaves `fs.write` and `shell.exec` out of the catalog. That test found a deadlock: a nested call's registry lists every tool's specs, including code-mode's, whose instance is busy running the script. The wasm host now answers `specs` early only while the tool plugin's `invoke` holds its instance: with the last list it gave, or an empty list if `specs` was never asked before (loading runs no guest code, so nothing fills the cache earlier). Any other holder (a first `specs`, instantiation) ends on its own, so concurrent `specs` callers wait for it and get the real list.
Phase 4 is done: the pdh-client fold puts a call with a `parent` under its `code.run` call (`ToolCall.children`, `calls_label` "script · N calls", `script_first_line`), from a backlog and live alike; the GUI and TUI show the script row collapsed and the nested calls one level deeper when it is expanded, and a nested approval shows "from script `<first line>`" with Deny and Deny-and-stop (TUI: `s`), which sends `approval.respond` with `stop: true`; a plain approval has no stop. The trajectory panel reads `tool.call.requested`: a nested TOOL row sits at indent 2 and its `code.run` row's meta reads "<duration> · N calls". Tested by the pdh-client transcript tests, the GPUI nested-row and approval tests, the TUI render and key tests, and the trajectory fold test with a nested fixture.

Each phase is one or a few commits; each goes through `self.check` and `self.eval`, and each can be run on its own in codemax mode.

## Open questions

- Resolved (phase 3): the registry does not check that `parent` names an in-flight `code.run`. It doesn't need to: a forged `parent` only adds the `callable` restriction, and leaving `parent` off is always possible, so checking it would enforce nothing. What `parent` buys is display: a nested approval shows the parent's script when the parent is in flight. The plan-mode catalog filter is done (`mode_callable`).
- Resolved (phase 3): deny-vs-stop is `ApprovalRespond.stop`; a stopped nested call finishes `denied` with `stop: true`, and the script ends with error kind `stopped`.
- Resolved (phase 4): the GUI and TUI send `stop` (Deny and stop) and render "from script `<first line>`" on a nested approval.
- Deferred: approvals answered on stdin (`pdh run`) have no deny-and-stop answer; only a plain deny. No GUI or TUI path depends on it.
- Open: the GUI's Deny and stop is a button only (Y/N answer the bar); the TUI has `s`. A GUI shortcut for it is a small follow-up, not needed by any phase.
- Later: a hung nested call that is not awaiting an approval is not bounded by the script deadline; the script waits on it.
- Later: QuickJS-ng has no stack limit under WASI, so runaway recursion traps on wasmtime's stack cap: the invoke fails (the instance is discarded) instead of the script getting a catchable RangeError with its partial results.
- Phase 6: a nested call still emits `context.injected` even though its result goes to the script, not the context, so stats overcount.
- Phase 6: keep the full, uncut value of a cut result in the blob store so it can be fetched later.
- Phase 5: the `callable` globs live in the registry's config for now; the code-mode patch must set them there or move them.
- Phase 5: code-mode is not mounted in any profile yet; the Settings switch, the code-mode patch and `/codemode` come with it.

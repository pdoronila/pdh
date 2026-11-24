# 0010: Coding parity

Status: accepted (Phase 8, 2026-11-04)

## Context

Phase 8 makes PDH a coding agent on par with the tool building it:
- precise edits, search, diagnostics and git;
- history that outlives the context window;
- subagents in their own worktrees;
- MCP servers, web search and fetch;
- hooks.

Outside content (pages, search results, MCP output) must reach the model as data, never as instructions. The kernel stays unchanged at 1,914 lines.

## Decisions

### Coding tools (WASM)

1. **`tool-edit`** (`fs = workspace:rw`):
   - `edit.replace` is an exact match. A missing match names the closest line (bigram similarity); an ambiguous one lists every line it matches. `replace_all` is opt-in.
   - `edit.patch` applies a unified diff, all hunks of all files or none. A hunk whose line number is off still applies where its context fits uniquely.
   - `edit.create` refuses existing files. `tool-fs` gains `overwrite = false` (set in the coding profile), so whole-file rewrites of existing files are off there.
2. **`tool-search`, `tool-diagnostics`, `tool-git`** spawn processes through `exec@1`, so they run in the sandbox when the profile has one.
   - **`exec@1.run` additions:** `quiet` (no `tool.call.output` streaming) and `max_bytes` (a head cap, up to 4 MB). The result carries separate `stdout`/`stderr` and `truncated`, so JSON output (`rg --json`, `cargo --message-format=json`) parses whole.
   - **Arguments** are single-quoted for `sh -c`. Anything that looks like an option, or a path with `..`, is refused.
3. **`git.push` is guarded.** Its spec sets `requires_approval`, so a human answers every push, and `force`/`reset`/`hard` arguments are refused. The tool offers no history rewrites at all.
4. **Spec flags for WASM tools** ride in the input schema as `"x-pdh": {"requires_approval", "untrusted"}`. The WASM adapter lifts them to the spec and removes them from the schema the model sees. The WIT is unchanged.
5. **rust-analyzer over LSP is deferred.** It is optional in the phase, and it is not installed by default (`rustup component add rust-analyzer`). It would be a process plugin of its own.

### Untrusted content

6. **The registry wraps output from untrusted tools.** When a spec says `untrusted` (`web.*`, every MCP tool unless the server is configured `trusted`):
   - the registry wraps the output (and an error message) as `<untrusted source="tool">…</untrusted>`;
   - it defuses any marker inside the content (`<untrusted` becomes `&lt;untrusted`), so a page can't close the wrapper or open a fake one;
   - `tool.call.finished` records `untrusted: true`.
7. **`prompt-base` explains the marker** in a new required section, `untrusted-content`. Prompt sections come only from prompt plugins: no tool feeds them, so outside content can only ever be a tool result.
   - **Limit:** with the scripted model, the tests show where the content goes; they cannot show that a model ignores it.

### Hooks

8. **The `hooks` plugin provides `hook@1`** (native until ADR 0015 made it WASM). The registry calls it (an optional dependency) before a tool starts (`before_tool`) and after it finishes (`after_tool`, `after_edit`).
   - **Matching:** hooks match tool-name and path globs. Paths come from the call's `path` or a diff's `+++` lines.
   - **`annotate`** adds the command's output to the result the model sees (`hook_notes`).
   - **`block`** stops a call (status `blocked`) or turns its result into an error.
   - **`end_of_turn` hooks** run on `session.turn.finished` and emit `session.note`, which the session store folds into the start of the next user message.
   - **Execution:** commands go through `exec@1` with `PDH_HOOK`, `PDH_TOOL` and `PDH_FILES` exported, and every run logs `hook.ran`.
   - **Example:** `profiles/patches/rust-hooks.toml` runs cargo check after Rust edits.

### Compaction

9. **The session store's fold is seq-aware.** It folds into a `View` of messages, each with the seq of the event that started it.
   - **`context.compacted {summary, keep_from_seq}`** replaces everything before `keep_from_seq` with the summary. The summary leads the first kept user message, or becomes its own user message before an assistant message.
   - **Only the model's view shrinks.** The log keeps every event, and a resumed session refolds to the same view.
   - **A new `view` method** returns messages with their seqs.
10. **The loop asks `compactor@1.maybe_compact` before each model request.** The service is optional; the loop runs without one.
    - **Trigger:** a strategy compacts above `threshold × context_window` tokens (defaults 0.75 and 128,000; Phase 9's model catalog will supply the window). The token count is the larger of the last `model.response` input tokens and a chars/4 estimate.
    - **The cut** keeps the last `keep_turns` user turns. Within one long turn, it keeps the last `keep_messages` messages and cuts before an assistant message, so tool calls and results stay paired. Long single-turn tasks therefore compact too.
    - **The current request is pinned by code.** When the cut falls inside the current turn, the compactor appends the turn's opening user message verbatim under the summary ("The user's current request"), and carries it forward from an earlier summary on the next compaction. The summarizer is asked to quote it too, but a smaller model didn't: its summary named a task it had come across as the request, and the session lost what the user asked for (2026-11-24).
    - **Strategies** are separate native plugins for the same slot, which makes them swappable:
      - `summarize` asks `model@1` (`purpose: "compaction"` in the request);
      - `truncate` drops the old messages with a note, carrying earlier notes forward.

      (Since ADR 0015 both are the `strategy` config of one WASM plugin, `plugins/compactor`.)

### Subagents

11. **`agent.run {tasks}` runs child sessions concurrently.** The `subagent` native plugin lives in pdh-daemon, because it starts sessions.
    - **Each child** is a real session whose `session.started` carries `parent {session, call_id}`.
    - **Profile:** the task's `profile`, or the parent's minus `subagent` (no recursion).
    - **Budgets:** `max_steps` sets the loop's limit. `max_tokens` cancels the turn when model usage passes it (`session.turn.cancelled {reason: "budget"}`).
    - **Worktrees:** with `worktree: true`, the child works in `$PDH_HOME/worktrees/<id>` on `pdh/sub-<id>`, and its changes are committed there, so the branch carries the work for the parent to merge.
    - **Parent log:** `subagent.started` and `subagent.finished`, caused by the tool call.
12. **The session's `Children` decides where children run.** It is set through `Session::start_with(options, Links)`.
    - **Under the daemon,** children are daemon sessions: listed with `SessionInfo.parent`, nested under their parent in the TUI, with approvals answered by clients.
    - **In-process,** they inherit the parent's approval mode.

### MCP and the web

13. **`mcp-bridge`** is a Rust process plugin on the official `rmcp` client, covering stdio and streamable HTTP.
    - **Tools** are `tool@1` specs named `<server>.<tool>`, so policy, approvals and the log apply as for any tool.
    - **Reconnects:** a server that drops reconnects with backoff, and its tools leave `specs` while it is down (`mcp.server.up`/`down`).
    - **Hot-adding a server** is a config change, which reloads the slot.
    - **`initialize` doesn't block the host.** The host doesn't wait for its reply, so the bridge holds calls until the first connection round finishes.
    - **Process plugins now receive their granted env values** (`ProcPlugin::with_env`; the session's values over the daemon's). `"${NAME}"` in a server's `env`/`headers` substitutes them, and the redactor already knows them.
14. **`web-fetch` and `web-search` are WASM tool plugins with ordered providers inside each:**
    - **fetch:** local GET, then Jina Reader, then Firecrawl.
      - **Local** respects robots.txt, follows redirects, caps size and converts HTML to Markdown with `htmd`. A JavaScript shell falls through. It refuses local and private addresses unless `allow_local`.
      - **Firecrawl** allows 2 requests at once.
    - **search:** Tavily, then Exa. A missing key, 429 or out-of-credits status falls through. `web.credits` events feed a "Search credits" row in `cost-panel`.

    Providers live inside the plugins rather than as separate plugins: the WIT has no provider world, and adding one isn't worth it for three HTTP calls each. `pdh-guest` gains `http::get` and response headers.

### Profiles

15. **`profiles/coding.toml`** brings it together, with `profiles/patches/rust-hooks.toml` and `profiles/patches/mcp-github.toml` as patches.
    - **Allowed:** reads, search, edits, cargo, branch and commit.
    - **Asks:** shell, subagents and MCP tools.
    - **Always a human:** pushes.

## Consequences

- **Tests** use the scripted model, real cargo, git and rg, fake MCP servers (Python, stdio and HTTP), and a fake web server. No real API is called. They cover:
  - a cross-crate fix with a commit;
  - edit, diagnostics and git refusals;
  - hooks (annotate, block, end-of-turn note);
  - compaction (summarize, resume, truncate within one long turn);
  - two parallel subagents in worktrees, a token budget, and daemon listing;
  - MCP through the bridge (untrusted marking, an injected page, reconnect, hot-add, a granted secret redacted);
  - web fallbacks and credits;
  - the coding profile booting.
- **The mock model is compaction-aware.** It answers summary requests, and it adds compacted assistant turns back into its step count, so scripts run past compactions.
- **Not done:**
  - rust-analyzer LSP;
  - removing old subagent worktrees (they stay under `$PDH_HOME/worktrees` with their branches);
  - pre-approval refusal of a forced push (a guarded call asks before the tool sees its arguments, so a human may be asked about a push the tool would refuse);
  - the context window per model (Phase 9).

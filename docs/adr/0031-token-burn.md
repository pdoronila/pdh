# 0031: Token burn: smaller contexts, fewer cache misses, code mode by default

Status: proposed (2026-11-27). Builds on ADR 0011 (providers, `claude-plan`), 0018 (session settings), 0025 and 0029 (codemax), 0030 (code mode).

## Context

PDH as a daily driver uses plan limits (`claude-plan`) and Command Code credit faster than Claude Code does for similar work. Measured from `$PDH_HOME/sessions/*/session.jsonl` over two days (2026-11-25 to 2026-11-27, all sessions, `model.cost` events):

| Provider | Calls | Input tokens | From cache | Uncached |
| --- | --- | --- | --- | --- |
| claude-plan (Opus 5.5) | 1,802 | ~120M | 93% | 8.0M |
| commandcode (Inkling 2 Mini, GLM 5.3 Flash, DeepSeek V4 Flash) | 1,567 | ~80M | 88% | 9.3M |
| local | 70 | 4.0M | 88% | 0.5M |
| **Total** | 3,435 | **200M** | 91% | 17.8M |

Context per call: median about 51k tokens; the largest 10% are above 142k (claude-plan) or 89k (commandcode); the largest was 265k. Factory reviewer sessions account for about 14% of input.

What restarting does **not** cost: `Sessions::resume` (`crates/pdh-daemon/src/server/sessions.rs`) rebuilds a session from its log and calls no model; queued messages wait. A resumed session keeps its id and log.

What drives the burn, largest first:

1. **`fs.read` returns whole files.** No line range; capped at 256 KB (`plugins/tool-fs/src/lib.rs`, `MAX_READ`). Average result 22.6 KB; 208 of 491 reads over 20 KB; half of all tool-result bytes (11.1 MB of 22.7 MB). Each read stays in the context and is re-sent on every later step. Claude Code's Read takes `offset`/`limit` and defaults to about 2,000 lines. `shell.exec` (1,634 calls, avg 5 KB) is second.
2. **Compaction never fires on Opus.** The compactor triggers at `threshold × context_window` (`plugins/compactor`, `threshold = 0.75` in `profiles/coding.toml`), and the catalog lists Opus 5.5 at 1,000,000 tokens, so it waits for ~750k. Only Command Code models ever compacted (42 compaction calls in two days, none on claude-plan).
3. **`claude -p` restarts miss the cache.** `proc-plugins/model-claude-sdk` keeps one `claude` process per session and restarts it, seeded with the transcript as one text message, when PDH's history stops matching what the process has seen: after a resume, a model swap (codemax handback, review turn) or a compaction. 52 calls with more than 20k uncached tokens cost 3.3M uncached tokens, 41% of claude-plan's uncached input. Restarts are not logged, so these are inferred from the cache numbers.
4. **Code mode is offered but not used.** `code_mode = true` in `settings.toml`; `code.run` is in the tool list with a full description; zero `code.run` calls in two days, against 1,634 `shell.exec`, 532 `search.grep` and 491 `fs.read`. The hint is a 34-token prompt section, `code.run` is the last of 50 tools, and every tool is also callable directly.
5. **Every call carries ~6k tokens of tool specs.** 50 tools (24 KB), including `terminal.*`, `pipeline.*`, `task.*` and `self.*` for every agent, plus `code.run`'s 4 KB description that repeats every tool's signature. Cached, but about 20M of the 200M.
6. **Accounting is wrong.** claude-plan reports ~22 output tokens per Opus call, which is impossible; `usage_of` in model-claude-sdk seems to keep the stream's first usage numbers. 615 claude-plan calls have no `purpose`. Budgets, `pdh codemax stats` and cost panels undercount.
7. **Project rules are dropped.** `project-rules` (CLAUDE.md, 4,017 tokens) doesn't fit the prompt-assembler budget (`DEFAULT_BUDGET = 6_000`) once other sections are in, so `prompt.section.dropped` fires every turn. Not a cost, but agents run without the repo's rules.

## Decisions

1. **Measure first, in the product.** `pdh log stats --tokens <session|last> [--since <date>] [--tree]`, beside the existing `--time` (same argument handling in `crates/pdh-daemon/src/logcli.rs`), sums `model.cost` by provider, model, agent and purpose (input, cached, uncached, output), tool-result bytes by tool, the context size distribution (median, p90, max), and lists cache misses (uncached > 20k). Every phase reports before/after with it. A fixed fixture task in the eval suite gives comparable numbers between commits.
2. **Bounded reads by default.**
   - `fs.read {path, offset?, limit?}`: lines, 1-based. Without `limit` it returns at most 2,000 lines and at most 64 KB, plus `total_lines` and, when cut, `truncated: true` and a `next_offset`. Long lines are cut at 2,000 characters.
   - `shell.exec` output is capped (default 32 KB; head and tail kept, the middle replaced by a marker that says how much was dropped). The cap is a tool config value.
   - Tool guidance tells the model to grep first and read ranges.
3. **Compaction has an absolute trigger.** The compactor fires at `min(threshold × context_window, max_context_tokens)`. `max_context_tokens` defaults to 160,000 and is set per model in Settings → Models (catalog override), so a 1M-window model doesn't wait for 750k. `keep_turns` and the strategy stay as they are.
4. **Old tool results are cleared without a model call.** A `context-trim` step (in the compactor, strategy-independent) replaces tool results older than `trim_after_turns` (default 3 user turns) and larger than `trim_min_bytes` (default 2 KB) with a stub: tool name, input summary, size, and "call again to see it". It runs in batches only when the context passes `trim_at` (default 100k), so the cached prefix stays stable between batches. The log keeps everything; only the model's view changes, as with compaction (`context.trimmed` event, like `context.compacted`).
5. **`claude -p` restarts are rare and visible.**
   - Every restart emits `model.provider.restarted {reason: resume|model_swap|compaction|mismatch, seeded_tokens}`.
   - One `claude` process per session **and model**: a codemax swap to another model and back reuses the first process when its history still matches.
   - After a resume or compaction, the new process is seeded with structured stream-json messages (user, assistant, tool use and tool result turns), not one flattened text block, so the seeded prefix is cacheable and the model sees the real shape of the history.
6. **Code mode is the default path for reads, not an option beside them.**
   - When code mode is on, read-only exploration tools (`fs.read`, `fs.list`, `fs.search`, `search.*`, `git.status`, `git.diff`, `git.log`) are **script-only**: offered inside `code.run`, not as direct tools. Like `allowed_callers`, this is presentation; the registry still accepts a direct call (it is not a security boundary).
   - Which tools are script-only is a list in the code-mode patch, so it can change without code.
   - The code-mode prompt section becomes a real hint with one worked example (grep, then read two ranges in parallel, return only what's needed).
   - The loop nudges once per turn when the model makes three or more single read calls in a row (a short system note, logged).
7. **Smaller tool lists.**
   - Agents name their tools (`tools = [...]` in `agents/*.toml`, globs allowed); the default and self-improve agents drop what they don't use (`terminal.*` and `ui.*` unless asked for; `pipeline.*` outside the factory patch).
   - `code.run`'s description lists signatures only for the tools a script can call, compactly, and drops the ones also offered directly.
   - Deferred tools (listed by name, schema loaded on demand) are an open question, not part of this ADR.
8. **Accounting is right.** model-claude-sdk reports each API message's final usage (the `result` / last `message_delta` numbers, not the stream's first). Every `model.request` has a `purpose` (`turn`, `review`, `handback`, `compaction`, `title`, `web.extract`, ...). A test feeds a recorded stream and checks the totals.
9. **Project rules fit.** The prompt-assembler budget goes to 12,000 by default, and `project-rules` has a higher priority than optional sections, so it is the last to drop. A CLAUDE.md above its own cap (8,000 tokens) is cut with a marker, not dropped whole.

## Consequences
- Fewer tokens per step (bounded reads, trimming) and fewer steps (code mode); both multiply.
- The model sees less of old tool output. Trimming stubs say how to get it back; the log keeps everything, so replay and `pdh log` are unchanged.
- Code mode changes what the model is offered, so goldens that record tool lists change; evals need re-recording in their own commit.
- Cache behaviour changes at each trim or compaction (one miss per batch, by design), in exchange for a much smaller prefix afterwards.
- Accounting fixes raise the reported output tokens for claude-plan; budgets that were tuned on the wrong numbers may need new values.

## Phases
Each phase is one commit (or a few), tested on its own, with a before/after from decision 1 on the same fixture task.

0. **Measure.** `pdh log stats --tokens`; the accounting fixes (decision 8); an eval fixture task for token numbers. *Done when:* the command reproduces this ADR's table for the same window, claude-plan output tokens look sane on a recorded stream, and no `model.request` lacks a `purpose`.
   **Done.** `pdh log stats [<session> | --all] --tokens [--since <date>] [--tree] [--json]` (`crates/pdh-daemon/src/tokenstats.rs`) prints totals, the same by provider, model, agent and purpose, the context spread, tool-result bytes per tool (from `session.tool_result`, what went into the context) and the cache misses; sessions without a router (the mock profiles) are counted from `model.response`. On the real logs since 2026-11-25 it gives the table above (claude-plan 93% cached, commandcode 89%, median context 53k, max 265k, fs.read 49% of tool-result bytes). model-claude-sdk now settles each turn's output tokens from `result` (`settle`): `assistant` events carry a message's usage as it started, which is why claude-plan read ~21 output tokens per call. Purposes: every `model.request` since the router started stamping them (239087f, 2026-11-26) has one (default `turn`); the 924 without are all older. The fixture task is `evals/tasks/tokens-calc.toml` (a 3,000-line `ops.sh` read whole, a ~26 KB test run, twice); not in the baseline until phase 7.
1. **Bounded reads.** Decision 2. *Done when:* `fs.read` ranges and caps are tested (small file, huge file, offset past end, long lines), `shell.exec` truncation is tested, and the fixture task's tool-result bytes drop.
   **Done.** `fs.read {path, offset?, limit?}` (`plugins/tool-fs`, `slice`): at most 2,000 lines and 64 KB (a `limit` still stops at 64 KB), lines cut at 2,000 characters (`long_lines_cut`), `total_lines` always, `offset`/`lines` when a range was asked for or the read was cut, `truncated` and `next_offset` when lines are left, a `note` for an offset past the end. `shell.exec` (`plugins/tool-shell`, `shape`) returns one `output` instead of exec@1's overlapping `output` tail and `stdout`/`stderr` heads (a short output used to be sent twice); a longer one keeps its start and end around `[... N bytes of output dropped ...]`. Its cap is `max_output_bytes`, default **16 KB**, not the 32 KB above: exec@1 already kept 8 KB of head and 8 KB of tail, so 32 KB would have made long outputs bigger than before. Tool guidance and the `fs.read` description say to search first and read ranges. Fixture task: input 223,486 → 89,500 tokens, tool-result bytes 234,421 → 102,248 (fs.read 199,234 → 67,009; shell.exec 34,786 → 34,838), median context 55,688 → 22,176. The other mock tasks grow 3–7% from the longer tool guidance (the mock counts the system prompt).
2. **Compaction trigger.** Decision 3. *Done when:* a session on a 1M-window model compacts at `max_context_tokens` in a test, and Settings → Models shows and saves the value.
   **Done.** The compactor's limit is `min(threshold × window, model_limits["provider/model"] or max_context_tokens)`, default 160,000 (`Settings::limit`). Settings → Models shows a "compacts at" field and Set button per ticked model; `settings.general {context_limits: {id: n | null}}` saves `context_limits` in settings.toml, and `settings::context_limits` adds them to the compactor's `model_limits` when a session's profile is built (under the profile's own values, not in `--safe`, only when there is a compactor). As built, not a catalog override: a catalog override row replaces the whole row (prices too), and only the compactor reads the value. Tested by the compactor unit test, `compaction::a_big_window_compacts_at_max_context_tokens` (1M window, limit 2,000), the user-settings and compose tests, and the GUI test `models_section_shows_and_saves_compaction_limits`. The fixture task is unchanged (far below either limit).
3. **Tool-result trimming.** Decision 4. *Done when:* trimming is tested (what is trimmed, what is kept, batching at `trim_at`, the stub text, `context.trimmed` in the log, replay unchanged), and the fixture task's median context drops.
   **Done.** The compactor trims before it compacts (`trim_candidates`, `apply_trim`): past the trim threshold it emits one `context.trimmed {trimmed: [{call_id, stub, bytes}], bytes, tokens_before, tokens_after}` for every result older than the last `trim_after_turns` user turns and over `trim_min_bytes`; the stub reads `[trimmed: <tool>(<input>) returned N bytes, cleared from the context to save tokens; call it again to see it]`. session-store folds it (the results' outputs become the stubs, their images go, the size reading resets). As built, the threshold is `min(trim_at, ¾ × the compaction limit)`: with `trim_at` alone, a 128k-window model (compacting at 96k) would compact before it ever trimmed. `trim = false` turns it off. The eval format gained `follow_ups` (more user turns after `prompt`) for a multi-turn fixture, `tokens-calc-long` (five turns reading 64 KB ranges of ops.sh), and `mock-coding` mounts the compactor (truncate). On it: before, one truncation and median context 67,257 (630,058 input tokens over 11 calls); after, two trims, no compaction, median 55,609 (619,930). The single-turn `tokens-calc` is unchanged: nothing there is old enough. Tested by the compactor and session-store unit tests and `compaction::old_tool_results_are_trimmed_without_a_model_call` (stubs in later requests, recent results whole, every result whole in the log, a resumed session refolds the same view, replay identical, no model call).
4. **`claude -p` restarts.** Decision 5. *Done when:* restarts are logged with a reason; a codemax swap and back reuses the process (fake_claude test); a resumed session seeds structured messages; the 41% figure is re-measured.
5. **Code mode by default.** Decision 6. *Done when:* script-only tools are hidden from the direct list when code mode is on and still work inside `code.run`; the nudge fires and is logged; an eval task shows `code.run` used and fewer steps than with code mode off.
6. **Tool lists and project rules.** Decisions 7 and 9. *Done when:* agents' tool lists are applied (test), `code.run`'s description shrinks, `project-rules` is no longer dropped in the coding profile, and tool-spec bytes per call drop.
7. **Wrap-up.** Re-measure the whole fixture task and a real session, update this ADR's status with an "As built" section and the numbers, update CLAUDE.md and the plugin-authoring skill (`cargo pdh gen-skill`) where tools or config changed. Goldens and the baseline in their own commit.

## Open questions
- Deferred tools (names only, schemas on demand) as in Claude Code's tool search: worth it once tool lists are per agent?
- Should trimming keep the first N lines of a trimmed result rather than a bare stub?
- Is 160k the right default for `max_context_tokens`, or should it come from the plan's limits?
- How do plan limits count cache reads? Anthropic doesn't publish this; the plan assumes smaller contexts help either way.

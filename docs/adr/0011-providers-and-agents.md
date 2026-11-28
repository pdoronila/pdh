# 0011: Providers, agents and routing

Status: accepted (Phase 9, 2026-11-04)

## Context

Phase 9 makes PDH the daily driver across Claude, OpenRouter, Command Code, Bedrock and local models. Until now:
- a session had exactly one `model@1` provider;
- keys came only from the shell environment;
- nothing knew models' prices or context windows;
- an "agent" wasn't a first-class thing;
- Claude Code was reachable only as an opaque Python script.

The kernel stays unchanged at 1,914 lines.

## Decisions

### Credentials

1. **Secrets live in the OS keychain** (`pdh-credentials`, on `keyring-core`): the macOS Keychain, and Linux kernel keyutils so Linux builds without D-Bus.
   - **macOS goes through `/usr/bin/security`** (as gh and go-keyring do), with the value passed on stdin, hex encoded, and a 20 s limit so an unanswered prompt is an error, not a hang. Items the pdh binary saved itself could be read only by that exact build, so every rebuild or self-upgrade lost access to them. Items `security` saves name that tool, which never changes. The trade-off: any program running as you can read pdh's keys through `security` without a prompt. Keys saved by an older build have to be saved again; the error says how.
   - **Keys** are the env var names profiles already grant (`ANTHROPIC_API_KEY`, …), so plugins and profiles are unchanged.
   - **Lookup order:** a session resolves a granted name from the client's env, then the keychain, then the process env.
   - **Redaction:** every resolved value goes to the redactor.
   - **`pdh auth add|remove|test|list`:** provider presets map provider names to env names. Values come from a hidden prompt or stdin, never argv, and are never printed. A names-only index lives in `$PDH_HOME/credentials.json`.
   - **Tests never touch the real keychain** (one ignored test does, run by hand): a session gets a store only through `Links { credentials }`, which the daemon and `pdh run` set.
2. **`credentials@1`** (built-in) offers:
   - `has {names}` (no values);
   - `aws {profile, region}`: temporary credentials from the AWS chain via `aws-config` (env, profile files, SSO cache, `credential_process`, IMDS), cached until near expiry and registered with the redactor.

   It has no general `get`, because the kernel doesn't tell a service who is calling, so it couldn't check grants. Values keep flowing through the per-entry env grants, which are checked.

### Providers and the router

3. **One session, many providers.** A profile entry may say `as = "model-provider@1"`: its plugin provides that collection instead of `model@1`, labelled with its slot name, and its id gets `/<slot>`, so one plugin can fill several slots.
   - **`info`:** model adapters answer `info` with `{provider, plugin, model, base_url, models_url, api_key_env, auth}`.
   - **Labels:** `model.request` and `model.response` now name the slot as the provider.
4. **The native `router` is the `model@1` the loop and the compactor call.**
   - **Model list:** it tries the agent's `models` (`provider/model`, or a bare provider for its configured model) in order. A `/model` override (`model.selected`) goes first.
   - **Fallback:** a 429 (`rate_limit`), a 529 or "overloaded" (`overloaded`), or a 5xx, connect error or timeout (`outage`) cools the provider down (`cooldown_s`, or a `retry-after` in the error) and moves on. Other errors fail the request.
   - **Events:** every attempt is a `model.routed {provider, model, agent, attempt, reason, failed}`, and every answer a `model.cost {provider, model, agent, usage, dollars}` priced by the catalog.
   - **Budgets:** tokens and dollars per agent and per session (the session counts what subagents report). When an agent or session budget runs out, the router asks a human (a guarded `budget.extend` approval) whether to allow one more of it; a yes is logged as `budget.extended` and raises that limit, a no (or `--yes`, which never answers guarded asks) refuses the request with `budget.exceeded`. `ask_to_extend = false` restores the plain refusal. A `daily_budget` never asks. `budget.status` follows each priced call and shows the raised limit.
   - **Restarts:** spend is folded from the log at mount, so it survives remounts and resumes.
5. **`model-catalog@1`** (built-in) holds context windows, tool and thinking support, and prices.
   - **Layers, later winning:** the shipped `catalog/models.toml` (Anthropic first-party prices, embedded in the binary); live lists cached for 24 h in `$PDH_HOME/catalog.json` (OpenRouter `/models` with prices and `supported_parameters`; Anthropic `/v1/models`; any OpenAI-compatible `/models`, free on localhost); the slot's `models` config.
   - **Cross-provider pricing:** a model without its own entry is priced across providers by base name (`us.anthropic.claude-opus-5-5-v1:0` → `claude-opus-5-5`) and marked `first-party price`. Bedrock is partner-priced, so exact prices belong in config.
   - **`pdh models [--refresh]`** prints the table.
   - **The compactor** takes its window from here unless configured.
6. **Provider presets** are patch files in `profiles/providers/`:
   - `anthropic` (API key);
   - `anthropic-oauth` (setup-token, with the Extra Usage billing note);
   - `claude-plan` (`model-claude-sdk`, plan limits);
   - `openrouter` (attribution headers, live list);
   - `commandcode`;
   - `bedrock`;
   - `ollama`, `lmstudio`.

   `profiles/coding.toml` now routes, with Command Code as its first provider.
7. **`model-bedrock`** (WASM) uses Converse and ConverseStream.
   - **Signing:** SigV4 is implemented in the plugin and checked against AWS's `get-vanilla` test vector.
   - **Responses:** an AWS event-stream decoder with prelude and message CRC checks.
   - **Requests:** messages alternate roles with tool results in user turns, tool names encode `.` as `__`, and `additional_fields` carries Claude's `thinking`.
   - **Errors:** stream exceptions keep an HTTP status (`throttlingException` → 429), so the router can fall back.
   - **Credentials:** granted `AWS_*` values, else `credentials@1.aws`.

### Agents

8. **An agent is `agents/<name>.toml`** with `models`, `tools`, `persona`, `instructions`, `policy`, `budget`, `session_budget` and `max_steps`.
   - **Found in:** `$PDH_HOME/agents`, `<workspace>/agents`, `<workspace>/.pdh/agents` and `./agents`, or by path.
   - **Applying it** is a layer over the session's base profile (`profile.base.toml`): router models, agent and budget; the registry's new `tools` allowlist (other tools are neither offered nor dispatched: "not available to this agent"); prompt-base's persona and a new `instructions` section; policy rules ahead of the profile's; the loop's `max_steps`.
   - **Switching** happens between turns, reloading only the changed slots, so history is kept. Switches log `agent.switched`, and `session.started` names the agent.
   - **Children inherit the picked model.** A model picked in a session (`session.model`, `/model`, the picker) is a `model.selected` event, not part of the profile. A child session starts with the same pick: an `agent.run` subagent, and a `sessions@1` child such as a pipeline stage or a review. The exception is a child whose task names a profile, or an agent with `models` of its own: that agent's models are what it is for.
9. **Protocol:** `agent.list`, `session.agent`, `model.list` (catalog entries for the session's providers, optionally refreshed), `session.model`, and `session.create {agent}`.
   - **TUI:** `/agent [name]`, `/agents`, `/model [provider/model]` and `/models`, with the agent and last routed model in the status bar.
   - **`pdh run --agent <name>`** applies an agent from the start.
   - **Subagents:** `agent.run` tasks take `agent`. Children report `{agent, tokens, dollars}` in `subagent.finished`, and the parent's router and cost panel count them.

### External agents

10. **`agent-cli`** (a Rust process plugin) turns whole agent CLIs into tools, `<name>.task {prompt}`.
    - **Transports:**
      - Claude Code headless: `claude -p --output-format stream-json`, on your plan.
      - Codex: `codex exec --json`, usage priced from the catalog.
      - ACP: `initialize`, `session/new`, `session/prompt`, `session/update` notifications, and `session/request_permission`, answered by a human through a new `tool-registry@1.ask` that reuses the approval round-trip. ACP is used when `acp_command` is set or `kind = "acp"`.
    - **Mapping:** each external tool call becomes `tool.call.requested`, `started` and `finished`, with `call_id = "<parent>/<id>"`, `external` and `parent_call`, caused by the parent call, so `pdh log tree` and the TUI nest it. Messages are `tool.call.output`; spend is `model.cost {provider: <agent>}`.
    - **Presets:** `profiles/agents-external/{claude-code,codex}.toml`. The Phase 6 `subagent-claude` patch now uses `agent-cli`, and keeps its tool name `claude.task`.

### Cost panel

11. **The panel folds** `model.cost`, `subagent.finished`, `budget.status` and `web.credits` into:
    - session spend, children included;
    - tables per provider and per agent (subagents as `<agent> (subagent)`);
    - one stat per budget;
    - search credits.

    Sessions without the router keep the Phase 6 per-model view.

## Consequences

- **Tests:**
  - **Fakes:** Anthropic SSE, OpenAI SSE, Bedrock event stream (Python, stdlib), and fake `claude`, `codex` and ACP agents.
  - **Covered:** keychain resolution and redaction; the AWS profile chain; router order, cooldowns, no fallback on a 400, overrides, budgets across a resume, and catalog pricing; live list parsing; Bedrock signing and decoding; agent switches; mapped external calls and ACP permissions.
  - **The acceptance test** runs the full plan → delegate → rate-limit → Bedrock path and reconciles the cost panel with the logged costs.
- **Not done:**
  - Bedrock live model lists (they need SigV4 on the control plane);
  - exact Bedrock prices (partner pricing; configure them);
  - a `progress` node in the view tree (budgets render as stats);
  - a picker UI for `/agent` and `/model` without arguments (the TUI lists the choices in the status line);
  - the native GUI's slash commands;
  - per-request Retry-After headers (only hints in error text are read).

## Amendment (2026-11-28): every call at API rates; budgets

- **Price lookup, first match wins** (`Catalog::lookup`):
  1. the slot's config `models`;
  2. the provider's own entry: shipped `catalog/models.toml` (`[[model]]` or a `[[price]]` row), then its cached live list;
  3. a reference price by `base_name` (provider prefix, vendor path, Bedrock region and `-v1:0` stripped): first the shipped table (first-party rows first), then OpenRouter's public `/models`, cached as provider `openrouter-ref`. That list is only for prices and is never listed as models; variants (`:free`, `:thinking`) are skipped. A miss with a stale list asks for a refresh.
- **Plan usage is priced at API rates.** `claude-plan` has no `$0` rows any more, so its calls take Anthropic's prices through layer 3. The dollars are there so you can see what the work would cost; plan limits aren't per-token billing. `model.cost` also carries `price_source`. A call that no layer can price logs `dollars: null`.
- **Dollar limits are unlimited unless you set them.** A budget with tokens only never limits dollars. Built-in agents set tokens only (`self-improve`: 10M per task, 50M per day).
- **Settings win per field.** `agent::apply` fills `budget`, `session_budget` (a self-improvement agent's `task_budget` first) and `daily_budget` field by field. A field already on the router slot (Settings → Budgets, ADR 0024) stays, and the agent's fields only fill the gaps. An agent without a budget leaves the slot's as it is.

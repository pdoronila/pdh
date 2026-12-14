# 0024: A Settings page, its layer, and secrets that stay in the daemon

Status: accepted (2026-11-22).

## Context
Setting PDH up meant editing TOML and running commands: `pdh auth add`, `claude` then `/login`, profile patches, agent files for budgets. The GUI had no plugin UI. Nothing showed whether Claude Code or Codex was installed or logged in, and an expired Claude login made every turn fail with nothing pointing at the cause.

## Decisions
1. **A layer the page owns: `$PDH_HOME/settings.toml`.** It is composed after `profile.patch.toml` (which stays yours to edit by hand) and before `--patch` files. It is recorded in `layers`, and skipped in `--safe`. The daemon rewrites it whole. It holds:
   - `[[plugin]]` entries, as in a patch:
     - `remove = true` for plugins switched off. A switched-off built-in slot (catalog, budgets) is no longer re-added;
     - the `model` slot's budgets, deep-merged into the router config: `daily_budget`, `session_budget`, `budget`, `ask_to_extend`;
   - `patches`: names every new session starts with, which `session.create` adds;
   - `default_profile`;
   - `aws` (Bedrock's region and profile);
   - `clis` (a command per CLI when it isn't the one on `PATH`).
2. **Protocol (additive):**
   - **`settings.get`:** the whole page. It has:
     - CLIs (probed);
     - providers and every credential preset, as stored yes/no;
     - the default profile's slots (enabled, or locked as required);
     - patches (with `agents-external/`);
     - budgets and general.
   - **Changes:** `settings.credential`, `settings.plugin`, `settings.patch`, `settings.budgets` and `settings.general` each change the file or the keychain and answer the page again.
   - **`settings.check {cli}`** probes one CLI again. **`settings.test {provider}`** lists the provider's models with its saved key.
3. **Secrets stay in the daemon:**
   - **Write-only:** a key is written to the keychain (`settings.credential`), and no method returns it.
   - **On the page:** the page reports stored yes/no.
   - **Test:** it uses the key inside the daemon and answers a count, a few model names, or the provider's error.
   - **Debug output:** `SettingsCredential`'s Debug redacts the value.
   - **In the GUI:** key fields draw `*` per byte, can't be copied or cut, are cleared when saved, and are dropped when the page closes.
4. **Agent CLIs** (`clis.rs`) are probed from the daemon, so with the `PATH` its plugins get, and each probe has a 10 s timeout:

   | CLI | Login check | Login command |
   |---|---|---|
   | Claude Code | `claude auth status --json` (`loggedIn`, method, expiry) | `claude auth login` |
   | Codex | `codex login status` | `codex login` |
   | Devin | not known: there's no status command, so it shows as unknown | `devin` |

   **Log in** runs the login command in a terminal tab of the main session (or the open one), using `terminal.run`, so the CLI's own sign-in flow runs as usual. Devin joins as an ACP agent (`profiles/agents-external/devin.toml`: `devin acp`), the way Codex can.
5. **Provider tests** (`keys.rs`):
   - **OpenRouter and Command Code:** OpenAI-compatible `GET /models`.
   - **Anthropic (key or setup-token):** `GET /v1/models`. These three reuse `catalog::fetch`.
   - **Bedrock:** `ListFoundationModels`, signed with SigV4. It uses the key pair saved in Settings (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, new presets), or else the standard AWS chain with the profile and region from Settings. The signer is `plugins/model-bedrock/src/sigv4.rs`, compiled into the daemon too, so one implementation is tested against AWS's test suite.
6. **The page** opens from the GUI header (⚙) or Cmd-,. Its sections are Agent CLIs, Providers & keys, Plugins (and patches), Budgets, and General: the default profile, plus this window's notifications and auto-restart, which live in `gui.json`.
   - **Applying changes:** they apply to new sessions. **Apply to open sessions** sends `session.configure {refresh}` (ADR 0018) to each loaded session.
   - **Keys:** while the page is open, the window's single-key shortcuts are off.
   - **TUI:** `/settings` shows a one-line summary.

8. **A local model** (2026-11-23): a "Local model (OpenAI-compatible)" provider card.
   - **Its fields:** server address (default `http://127.0.0.1:8080/v1`), model id (the Models button lists what the server has), context window, and an optional key (`LOCAL_API_KEY`, in the keychain).
   - **Where they're kept:** `[local]` in `settings.toml`. From it, the settings layer adds a `local` provider slot (`model-openai-compat`) to every new session, plus the model's catalog entry with its context window, so compaction plans for it.
   - **A partial save** keeps the other fields.
   - **Config for a built-in slot that isn't there yet** (the catalog's) is merged when compose adds that slot.
   - **Network:** `model-openai-compat` may also reach private network addresses (`192.168.*`, `10.*`, `172.*`, `*.local`), for a model server on another machine.
7. **Models** (ADR 0025): a Models section, with each provider's (and Claude Code's) **Models** button. They add `settings.models` and `settings.pick`, and `models` plus `[codemax]` in `settings.toml`.

## Consequences
- **No kernel or WIT change.** The protocol change is additive (`PROTOCOL_VERSION` stays 1).
- **Two hand-editable files** compose before CLI patches: `profile.patch.toml` and `settings.toml`. The page never touches the first.
- **Not done:**
  - per-session plugin editing in the GUI (the TUI's Plugins tab has it);
  - editing agents (`agents/*.toml`);
  - a ledger spend readout on the Budgets page;
  - Devin's login state.

## Amendment (2026-11-28): budget layering
- **Budgets merge per field** with the agent's (ADR 0011 amendment). Settings → Budgets writes `daily_budget`, `session_budget` and `budget` on the `model` slot, and the agent (applied after compose) adds only the fields that are still missing. So Settings `daily_budget = { dollars = 5 }` plus `self-improve`'s `{ tokens = 50M }` gives both limits.
- **An empty field means no limit.** The page saves only the fields you fill in; an empty dollars field writes nothing. Dollars are therefore unlimited unless set here or in an agent file. Spend is still shown, priced at API rates.

## Amendment (2026-12-03): providers and a no-web build
- **Local model (Anthropic Messages):** `[local_anthropic]` (base_url, model, context_window) mounts slot `local-anthropic` (`model-anthropic`, key `ANTHROPIC_LOCAL_API_KEY`, `x-api-key`) with a free catalog entry, like `[local]`.
- **Custom providers:** `[[custom_providers]] {name, base_url, models = [{id, name}], context_window?}`. Each mounts a `model-anthropic` slot named by the slug of its name with `auth = "bearer"` (`Authorization: Bearer`, no OAuth beta header) and key `ANTHROPIC_CUSTOM_<SLUG>_API_KEY` in the keychain; each model gets a catalog entry whose display name is the given name. `model-anthropic` takes a base URL with or without `/v1`. `settings.custom_provider {name, base_url, models, context_window?, api_key?, remove?}` adds, updates or removes one (the key is write-only); Models and Test use provider `custom:<slot>`.
- **OpenRouter and AWS Bedrock** leave the page (cards, key listing, SigV4 test). Their plugins, catalog entries and `pdh auth` presets stay, and `aws` stays in `settings.toml` (unshown).
- **Web switch:** `web = false` in `settings.toml` makes the settings layer remove every web slot (`web-search*`, `web-fetch*`, `web-core`). The Tavily, Exa, Jina and Firecrawl keys move to a "Web search & fetch" section with the switch.
- **`no-web` build:** cargo feature on `pdh-daemon`, `pdh-gui`, `pdh-tui` (`pdh_daemon::WEB_ENABLED`, mirrored in the clients). Compose drops every web plugin entry, the registry refuses `web.*`, the page reports `web: "compiled-out"` and leaves the web presets out, the GUI hides the section, `pdh --version` ends `(no-web)`. Releases ship it as extra `-no-web` tarballs (docs/releasing.md).

## Amendment (2026-12-14): custom Claude CLIs
- **What:** `[[claude_clis]] {name, base_url?, opus?, sonnet?, haiku?, api_key_helper?, context_window?, env?}`: Claude Code through a gateway, the way a shell function sets `ANTHROPIC_BASE_URL` and the model variables and then runs `claude`. It is for gateways that `claude` handles well and a direct Messages client (a custom provider) does not. Settings → Agent CLIs has a "Custom Claude CLIs" card (add, edit, remove, Test); it saves the whole list through `settings.general {claude_clis}`.
- **Slots:** each CLI mounts a `model-claude-sdk` slot `claude-<slug>` (`plan`, `code` and `sdk` are reserved). Its models are `claude-<slug>/opus|sonnet|haiku`, one per id that is set, passed as `--model <alias>`. Their catalog entries are free and named `<slug>-opus`, …, which is what the pickers show.
- **Environment:** the plugin's new `env` config is set after `STRIPPED_ENV` is removed. It holds `ANTHROPIC_BASE_URL`, `ANTHROPIC_DEFAULT_{OPUS,SONNET,HAIKU}_MODEL`, `ANTHROPIC_MODEL` (Sonnet, else the first) and `ANTHROPIC_SMALL_FAST_MODEL` (Haiku, else the default), then the CLI's own `env`.
- **Key:** `claude -p` keeps `--setting-sources project`, so the user's hooks, permissions, plugins and MCP servers stay out. The key helper comes in alone through `--settings '{"apiKeyHelper": …}'`: the CLI's `api_key_helper` if set, else the `apiKeyHelper` of `~/.claude/settings.json` (`$CLAUDE_CONFIG_DIR`). The plugin reads that file at every start (config `user_api_key_helper`), so a later edit to it applies. No key is ever stored by PDH for these.
- **Test** runs one short `claude -p` turn the same way, and reports what the model answered and which key helper was used.

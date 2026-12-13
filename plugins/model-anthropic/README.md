# model-anthropic

`model@1` provider for the Anthropic Messages API, with streaming text,
thinking and tool use. Behind the router, use the presets in
`profiles/providers/` (`anthropic.toml`, `anthropic-oauth.toml`), which add
it as a `model-provider@1`; store the key with `pdh auth add anthropic`.

```toml
[[plugin]]
slot = "model"
wasm = "../plugins-dist/model-anthropic"
env = ["ANTHROPIC_API_KEY"]
config = { model = "claude-opus-5-5", auth = "api_key" }
```

## Prompt caching

Every request carries `cache_control` breakpoints on the last tool, the
system prompt and the last message's last block, so the conversation so far
is read from cache on the next turn (direct API, gateways and custom
providers alike). Config `cache = false` turns them off; `cache_ttl = "1h"`
asks for the one-hour cache instead of five minutes.

## Auth modes

- **`api_key`** (default): a Console API key, sent as `x-api-key`. Reads
  `ANTHROPIC_API_KEY` unless `api_key_env` names another variable.
- **`oauth`**: the long-lived subscription token printed by
  `claude setup-token`, sent as `Authorization: Bearer` with the OAuth beta
  header. Reads `CLAUDE_CODE_OAUTH_TOKEN` by default.

**Billing note.** Since April 2026, subscription tokens used in third-party
harnesses such as PDH are billed per token from **Extra Usage**, not from
your plan's limits. To use plan limits, use
[model-claude-sdk](../../proc-plugins/model-claude-sdk/README.md), which
goes through the official `claude -p` CLI (preset
`profiles/providers/claude-plan.toml`), or hand whole tasks to the Claude
Code external agent (`profiles/agents-external/claude-code.toml`). Check
Anthropic's current terms before relying on any of these paths.

The variable must be listed in the profile entry's `env`. The manifest only
allows `ANTHROPIC_*` and `CLAUDE_CODE_OAUTH_TOKEN`, and the plugin can only
reach `api.anthropic.com` (plus localhost, for testing).

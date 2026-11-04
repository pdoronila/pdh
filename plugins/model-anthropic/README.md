# model-anthropic

`model@1` provider for the Anthropic Messages API, with streaming text,
thinking and tool use.

```toml
[[plugin]]
slot = "model"
wasm = "../plugins-dist/model-anthropic"
env = ["ANTHROPIC_API_KEY"]
config = { model = "claude-sonnet-4-5", auth = "api_key" }
```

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
goes through the official `claude -p` CLI. Check Anthropic's current terms
before relying on either path.

The variable must be listed in the profile entry's `env`. The manifest only
allows `ANTHROPIC_*` and `CLAUDE_CODE_OAUTH_TOKEN`, and the plugin can only
reach `api.anthropic.com` (plus localhost, for testing).

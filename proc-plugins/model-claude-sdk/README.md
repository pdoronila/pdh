# model-claude-sdk

`model@1` through the official `claude -p` CLI, signed in with your Claude
plan. This is a process plugin, so it runs as its own process rather than as
a WASM component.

```toml
[[plugin]]
slot = "model"
process = "../plugins-dist/model-claude-sdk"
config = { model = "sonnet" }     # also: claude_bin, extra_args
```

## How it works (propose-only)

- `claude -p` runs with stream-json input and output and its built-in tools
  disabled (`--tools ""`). Its only MCP server is an HTTP MCP server inside
  this plugin process that lists PDH's tools (`--strict-mcp-config`). It runs
  in an empty working directory, so no project settings, CLAUDE.md or hooks
  are loaded.
- When Claude calls a tool, the plugin returns that call to PDH's loop as the
  model's answer and holds Claude's MCP request open. PDH's tool-registry
  runs policy and approvals, executes the tool and logs the lifecycle. The
  result answers the held request, and Claude continues. **Claude never runs
  anything itself.**
- One `claude` process lasts a whole PDH session. If PDH's history stops
  matching what Claude has seen (resume, or a swap from another model), a
  fresh process starts, seeded with the transcript.
- The system prompt comes from PDH and identifies the agent as PDH. The
  plugin doesn't present itself as Claude Code.
- `claude` never times out a held tool call: the MCP server's `timeout`,
  `MCP_TOOL_TIMEOUT` and `CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT=0` are set
  (`tool_timeout_ms`, default one day). PDH's own tool timeouts and approval
  prompts decide how long a call may take. Otherwise a long test run, or an
  approval left waiting, makes Claude give up and move on while PDH is
  still running the call.
- `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN` and `ANTHROPIC_BASE_URL` are
  removed from `claude`'s environment, so the plan login is used. List any
  you want to keep in `keep_env`.
- When your plan's limit refuses a turn (`claude` reports a
  `rate_limit_event` with status `rejected`), the error reads
  `HTTP 429; retry-after: <seconds until the reset>`. Behind the router, that
  falls back to the next model in the list and keeps `claude-plan` cooling
  until the limit resets. Other API errors keep their status (`HTTP 529`
  is overloaded, 5xx an outage).

## Terms and billing

As of Anthropic's Help Center article
[Use the Claude Agent SDK with your Claude plan](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan)
(Oct 7, 2026 update), Agent SDK and `claude -p` usage draws from your
subscription limits when you're signed in with your plan. That policy has
changed several times in 2026. **Re-check the article before relying on this
path.**

## Testing

`fake-claude` (a second binary in this crate) is a test fixture that stands
in for `claude -p`: it speaks stream-json and is a real MCP client. The tests
never call the real CLI.

---
workspace: minor
model-claude-sdk: minor
context: patch
---
Custom Claude CLIs (Settings → Agent CLIs): Claude Code run through a gateway, the way a shell function sets `ANTHROPIC_BASE_URL` and the model variables before calling `claude`. Each CLI is named, offers `<name>-opus`, `<name>-sonnet` and `<name>-haiku` to the model pickers, and gets its key from its own key helper or the `apiKeyHelper` in `~/.claude/settings.json`; Test runs one short turn. `model-claude-sdk` takes `env`, `api_key_helper` and `user_api_key_helper`, and the context meter counts these CLIs as `claude -p`-wrapped.

---
compactor: minor
loop-react: patch
model-mock: patch
model-claude-sdk: minor
workspace: patch
---
Compaction summaries hit the provider's prompt cache: the compactor sends the session's conversation as the last turn sent it (same system prompt, messages and tool specs) plus one instruction to summarize the messages before the cut, to the same model (the loop's `model` and `params`, routed to the model whose window it checked), and falls back to the old fresh prompt when that would not fit, fails or comes back with a tool call; model-claude-sdk answers compaction requests from a one-shot process with no tools instead of feeding them to (or replacing) the session's `claude` process.

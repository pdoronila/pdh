---
model-openai-compat: minor
model-anthropic: minor
---
Prompt caching through model routers: model-openai-compat sends a stable per-conversation cache key (`prompt_cache_key`, `session_id` or both, plus `x-session-id`; config `cache_key`), adds Anthropic `cache_control` breakpoints for Claude models (`cache_control`, `cache_ttl`) and reads cached tokens from DeepSeek and Anthropic-style usage too; model-anthropic adds a rolling breakpoint on the last message so the conversation history is cached (`cache = false` turns breakpoints off, `cache_ttl` sets their ttl).

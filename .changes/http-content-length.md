---
plugins-workspace: patch
model-anthropic: patch
model-bedrock: patch
model-openai-compat: patch
otel-exporter: patch
web-fetch-firecrawl: patch
web-search-exa: patch
web-search-firecrawl: patch
web-search-tavily: patch
---
Plugin HTTP requests declare their body size (`content-length`) instead of sending it chunked, so gateways that cap chunked bodies (a LiteLLM proxy answering HTTP 413 once a conversation grows) take them.

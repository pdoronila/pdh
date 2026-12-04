---
workspace: minor
model-anthropic: minor
---
Settings → Providers & keys: a local Anthropic-Messages server and custom providers (name, base URL, bearer key, models), a web search & fetch switch with its keys, OpenRouter and AWS Bedrock cards removed; `model-anthropic` gets `auth = "bearer"` and takes a base URL with or without `/v1`; a `no-web` build (cargo feature, release tarballs `-no-web`) without web search and fetch.

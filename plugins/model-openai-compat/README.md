# model-openai-compat

`model@1` provider for any OpenAI-compatible `/chat/completions` endpoint,
such as DeepSeek, OpenRouter, or local servers like Ollama, LM Studio or
llama.cpp. It handles streamed text, reasoning (`reasoning_content` /
`reasoning`), tool calls (assembled from streamed deltas) and usage.

| Config | |
| --- | --- |
| `base_url` | e.g. `https://api.deepseek.com`, `https://openrouter.ai/api/v1`, `http://localhost:11434/v1` |
| `model` | model id for that endpoint |
| `api_key_env` | env var with the key; also list it in the profile entry's `env` (manifest allows `*_API_KEY`, `*_TOKEN`) |
| `headers` | extra headers, e.g. OpenRouter's `HTTP-Referer` / `X-Title` |
| `params` | merged into every request body (`temperature`, `max_tokens`, ...) |

Tool names go over the wire with `.` encoded as `__`, because the API only
allows `[a-zA-Z0-9_-]`. The plugin can reach any HTTPS host and localhost.

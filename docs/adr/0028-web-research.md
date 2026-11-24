# 0028: Web research: provider plugins, SSRF-safe fetch, cached extraction

Status: accepted (2026-11-24). Builds on ADR 0010 (item 14). Implemented in phases; each decision says which.

## Context
- **`web-search` and `web-fetch` each hold every provider inside one plugin.** One plugin holds several API keys and a `net` grant to every provider host. A new provider means a new build of the tool plugin.
- **`web-fetch` connects wherever a URL points.** The `net` capability matches the authority in the request, not the address it resolves to. A public name can resolve to loopback, a LAN host or a cloud metadata endpoint, and DNS can change between the check and the connect (rebinding).
- **Pages are large.** Output goes to the model whole. There is no cache, no token estimate, no way to read part of a page, and no cheap model to pull the relevant part out.

## Decisions

### 1. Plugin split (phase a: search; phase c/d: fetch)
- **`web-search`** (tool plugin, `web.search`): validates input, calls the providers, filters by domain, formats, emits events. It holds no key and has no `net` capability.
- **`web-search-tavily`, `web-search-exa`** (and `web-search-firecrawl`, the keyless tier the old plugin had): service plugins that `provide = ["web-search-provider@1"]`, a **collection** service like `model-provider@1`. Each:
  - holds exactly one key, read from the env var its config names (`key_env`; keys never go in config);
  - has `net` only to its own API host plus `localhost` and `127.0.0.1` for tests;
  - takes a base URL override in config.
- **`web-core`** (`plugins/web-core`, an rlib, no manifest, so `just plugins` skips it): the pure code the plugins share. Domain allow/deny matching, output formatting, the provider and fetcher contract types, the token estimate (phase c). It is unit-tested on the host target.
- **`web-fetch`** (tool plugin: `web.fetch`, `web.fetch_range`; phases c–e) uses `web-fetcher@1` for hard pages.
- **`web-fetch-jina`, `web-fetch-firecrawl`** (service plugins, phase d) provide `web-fetcher@1`, each with one key and one host, like the search providers.

### 2. The two service contracts (JSON methods, `service.call`)
- **`web-search-provider@1`**
  - `info {}` → `{name}` (`"tavily"`, `"exa"`, `"firecrawl"`).
  - `search {query, max_results, allowed_domains, blocked_domains}` → `{provider, results: [{title, url, snippet}], credits, cost_dollars}`.
  - A provider passes domain filters to its API where the API supports them. It always strips full page text: `snippet` is at most 300 characters, whitespace-collapsed.
  - Failure is `Err(text)` with a class word in it: `rate limited`, `out of credits`, `no API key granted`, or `HTTP <n>`.
- **`web-fetcher@1`** (phase d)
  - `info {}` → `{name}`.
  - `fetch {url, max_bytes}` → `{url, final_url, title?, markdown, credits?, cost_dollars?}`.
  - The same error classes.
- **Order** comes from the tool's config (`providers = ["tavily", "exa"]`). Names are matched against each provider's `info` name, found with `call_service_all` and called with `call_service_at`, as the router does for models. A name with no provider mounted is skipped; a mounted provider not named is not used. The manifest lists the service as `optional`, so the tool still mounts without one and says why a search failed.

### 3. `web.search` (phase a)
- **Input:** `{query, max_results (default 5, max 10), allowed_domains?, blocked_domains?}`. An empty query, or a `max_results` outside 1..=10, is an error that names the field.
- **Domain filters** are passed to providers that support them **and applied again afterwards** in `web-core`: a subdomain matches its parent (`docs.rs` allows `foo.docs.rs`, not `notdocs.rs`); a blocked domain beats an allowed one; both are case-insensitive. A provider that ignores the filter cannot leak a blocked result.
- **Fallback:** on any error (no key, 429, out of credits, anything else) the next provider is tried. If all fail, one short, actionable error: `every search provider failed: tavily: rate limited; exa: no API key granted`.
- **Output** is plain text, not JSON, one entry per result:
  ```
  [1] <title>
      <url>
      <snippet, max ~300 chars>
  ```
  The registry still wraps it in `<untrusted>`; the spec keeps `x-pdh: {untrusted: true}`.
- **`SearchProvider`** is a trait in `web-search` with a service-backed implementation (the `web-search-provider@1` collection) and a mock for tests. The fallback loop is plain Rust over the trait and is unit-tested on the host.
- **Why not JSON output:** the model reads it, and JSON punctuation costs tokens for nothing. The old `tried` array moves to the events below.

### 4. Events
- **`web.credits {provider, credits, cost_dollars?}`** is kept as it is: the cost panel's "Search credits" row reads it. Emitted by `web-search` for the provider that answered.
- **`web.search.attempt {provider, ok, error_class, latency_ms}`**, one per provider tried, caused by the tool call. They never carry keys, headers or request bodies.
- Phase c/d adds `web.fetch.attempt {fetcher, ok, error_class, latency_ms}`, `web.fetch.cache {hit, bytes}` and `web.extract {model, in_tokens, out_tokens}`.

### 5. SSRF: `net_public_only` in the host's HTTP gate (phase b)
- **The check is in `pdh-wasm-host`'s `HttpGate`, not in a plugin.** A plugin can't be trusted to resolve names the same way the connect does.
- **A plugin with `net_public_only` is checked like this:**
  - the host resolves the authority itself;
  - it refuses a request if any resolved address is loopback, private (RFC 1918), link-local (including `169.254.169.254` and the metadata names), CGNAT `100.64.0.0/10`, unique-local `fc00::/7`, unspecified, multicast, broadcast, or a v4-mapped IPv6 address whose v4 part is any of those;
  - it **connects to the address it checked**, not to the name again, so DNS rebinding can't swap the answer;
  - it applies the same check to each redirect hop.
- **`private_net = true`** on a profile's `[[plugin]]` entry switches the check off for that plugin (a user fetching from their own network on purpose). It is off by default and shown in the plugin's details.
- **The resolver is injectable**, so tests prove the refusals with a fake resolver and no real DNS.
- **The existing `allow_local` config in `web-fetch`** (used by the fixture web server) becomes `private_net = true` in the test profile.

### 6. The router takes a route and a purpose (phase e)
- **Why:** the extractor (decision 8) calls a model, and it should use a cheap local model, not the agent's turn model.
- **`route`** in a `model@1` `complete` request (`"local/<model>"`, or `"<provider>/<model>"`) names the candidate directly. It replaces the agent's model list for that call; fallback and budgets still apply.
- **`purpose`** (`"turn"` by default, `"extract"`, `"summarize"`) is passed through and recorded on `model.routed` and `model.cost`. `session-store` ignores responses whose purpose is not `turn`, so an extractor call never lands in the conversation.

### 7. Token estimate (phase c)
- **`tokens = ceil(chars / 3.5)`** in `web-core`. It is a budget guard, not an accounting figure.
- **Optional `tokenize_url`** in config: when set (a local server with a tokenizer endpoint), the plugin asks it for an exact count and falls back to the estimate on any error.
- Tool outputs carry the estimate so the model can choose `web.fetch_range`.

### 8. Fetch, extraction and cache (phases c–e)
- **`web.fetch {url, prompt?, max_tokens?}`** fetches, converts to Markdown, and either returns it (within `max_tokens`) or, with a `prompt`, has the extractor model (decision 6) answer from the page.
- **`web.fetch_range {url, start, end}`** returns a slice of the cached Markdown by line or character range, so a long page is read in parts without fetching again.
- **Cache:** in memory, LRU, **15 minute TTL**, caps on entries and on total bytes. The plugin's `memory_mb` is **256** to hold it. Keyed by final URL. A fetch that returns a cache hit says so and costs no credits. The cache is lost on reload; nothing depends on it.
- **Crates:**
  - `dom_smoothie` for readability extraction, **if it builds for `wasm32-wasip3`**. If it doesn't, the local path falls back to the current hand-written extraction and the ADR is amended.
  - `htmd` for HTML to Markdown (MIT/Apache).
  - **`html2md` is rejected: GPL-3.0.** The workspace is `MIT OR Apache-2.0`.

### 9. One profile patch (phase f)
- **`profiles/patches/web.toml`** gathers the web plugin entries (`web-search`, the provider slots with `as = "web-search-provider@1"` and their `env`, `web-fetch`, fetchers), so `coding` stays short and a user turns the whole set on or off together (`/patch web`).
- **Until then** (phase a) the entries live in `profiles/coding.toml` next to the old ones.

## Phases
| Phase | Delivers | Status |
| --- | --- | --- |
| 0 | This ADR | done |
| a | Search split: `web-core`, `web-search`, `web-search-tavily`, `-exa`, `-firecrawl`; events; compact output; tests and fixtures | done |
| b | `net_public_only` and `private_net` in `HttpGate`; injectable resolver | later |
| c | `web-fetch` rewrite: token estimate, `web.fetch_range`, cache | later |
| d | `web-fetcher@1`, `web-fetch-jina`, `web-fetch-firecrawl` | later |
| e | Router `route` and `purpose`; extractor | later |
| f | `profiles/patches/web.toml`; readability crates | later |

## Consequences
- **Good:**
  - one key and one host per plugin, so a leaked or misused plugin reaches one provider;
  - a new provider is a new small plugin, with no change to `web-search`;
  - the fallback loop is testable without WASM or a network;
  - the model gets compact text.
- **Costs:**
  - more plugins to mount (four for search: the tool and three providers);
  - a provider that isn't named in `providers` is silently unused;
  - a service call per provider tried.
- **Profile change:** `web-search` no longer takes `tavily_base` and `exa_base`; those move to the provider plugins' config. Profiles that name them must change. `coding.toml` is updated in phase a.

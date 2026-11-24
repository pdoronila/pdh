# 0028: Web research: provider plugins, SSRF-safe fetch, cached extraction

Status: accepted (2026-11-24). Builds on ADR 0010 (item 14). Implemented in phases; each decision says which.

## Context
- **`web-search` and `web-fetch` each hold every provider inside one plugin.** One plugin holds several API keys and a `net` grant to every provider host. A new provider means a new build of the tool plugin.
- **`web-fetch` connects wherever a URL points.** The `net` capability matches the authority in the request, not the address it resolves to. A public name can resolve to loopback, a LAN host or a cloud metadata endpoint, and DNS can change between the check and the connect (rebinding).
- **Pages are large.** Output goes to the model whole. There is no cache, no token estimate, no way to read part of a page, and no cheap model to pull the relevant part out.

## Decisions

### 1. Plugin split (phase a: search; phases c, d, d2: fetch)
- **`web-search`** (tool plugin, `web.search`): validates input, calls the providers, filters by domain, formats, emits events. It holds no key and has no `net` capability.
- **`web-search-tavily`, `web-search-exa`** (and `web-search-firecrawl`, the keyless tier the old plugin had): service plugins that `provide = ["web-search-provider@1"]`, a **collection** service like `model-provider@1`. Each:
  - holds exactly one key, read from the env var its config names (`key_env`; keys never go in config);
  - has `net` only to its own API host plus `localhost` and `127.0.0.1` for tests;
  - takes a base URL override in config.
- **`web-core`** (`plugins/web-core`, an rlib, no manifest, so `just plugins` skips it): the pure code the plugins share. Domain allow/deny matching, output formatting, the provider and fetcher contract types, the token estimate (phase c). It is unit-tested on the host target.
- **`web-fetch`** (tool plugin: `web.fetch` in phase b, extract mode in c, `web.fetch_range` in d) holds no key. It uses `web-fetcher@1` for hard pages (phase d2).
- **`web-fetch-jina`, `web-fetch-firecrawl`** (service plugins, phase d2) provide `web-fetcher@1`, each with one key and one host, like the search providers.

### 2. The two service contracts (JSON methods, `service.call`)
- **`web-search-provider@1`**
  - `info {}` → `{name}` (`"tavily"`, `"exa"`, `"firecrawl"`).
  - `search {query, max_results, allowed_domains, blocked_domains}` → `{provider, results: [{title, url, snippet}], credits, cost_dollars}`.
  - A provider passes domain filters to its API where the API supports them. It always strips full page text: `snippet` is at most 300 characters, whitespace-collapsed.
  - Failure is `Err(text)` with a class word in it: `rate limited`, `out of credits`, `no API key granted`, or `HTTP <n>`.
- **`web-fetcher@1`** (phase d2, a collection registered in `pdh-native` beside `web-search-provider@1`)
  - `info {}` → `{name}` (`"jina"`, `"firecrawl"`).
  - `fetch {url}` → `{markdown, title?, status?}`. (Decided in d2, simpler than the first sketch `{url, max_bytes}` → `{url, final_url, title?, markdown, credits?, cost_dollars?}`: a reader renders one URL, so `final_url` is the request's; the provider owns its size cap, 10 MB, and timeout, 30 s.)
  - Failure is `Err(text)` with a class word, as for search: `rate limited (HTTP 429)`, `out of credits (HTTP 432)`, `no API key granted`, `HTTP <n>: ...`, `timeout after <n>s`, `empty response`. `web-fetch` maps the text to a fetch failure class (`FetchFail::from_service`): `no API key` and `credit` → `unavailable`, `HTTP <n>` → that status's class, `rate limit` → 429, `timeout` → `timeout`, anything else → `network`; so every class falls through except a 404/410 or other 4xx.
- **Order** comes from the tool's config (`providers = ["tavily", "exa"]`; for fetch, `fetchers = ["local", "jina", "firecrawl"]`, with `local` built in). Names are matched against each provider's `info` name, found with `call_service_all` and called with `call_service_at`, as the router does for models. A name with no provider mounted is skipped; a mounted provider not named is not used. The manifest lists the service as `optional`, so the tool still mounts without one and says why a search failed.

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
- **`web.fetch.attempt {fetcher, ok, status, error_class, latency_ms, bytes}`** and **`web.fetch.done {method, mode, cache, tokens, truncated}`** (phase b; see decision 8) replace the earlier sketch of `web.fetch.cache`. Phase c adds `web.extract {model, calls, in_tokens, out_tokens}` and `chunks`/`extractor` on `web.fetch.done`.

### 5. SSRF: `net_public_only` in the host's HTTP gate (phase b, done)
- **The check is in `pdh-wasm-host`'s `HttpGate`, not in a plugin.** A plugin can't be trusted to resolve names the same way the connect does.
- **Manifest:** `[capabilities] net_public_only = true` (default false; it narrows `net`, never widens it). The host's `Grants` carries it as `net_public_only`.
- **Profile:** `private_net = true` on a `[[plugin]]` entry (or a patch entry) lifts it for that plugin. It is a **host grant**: it is read from the profile entry, never from the plugin's config. It is off by default, is not inherited when `plugin.load` swaps a slot's source, and a manifest without `net_public_only` ignores it.
- **What `HttpGate::send_request` does for a plugin with `net_public_only`:**
  1. matches the authority against `net` as before;
  2. resolves the host itself through a `Resolver` (the default `SystemResolver` runs `getaddrinfo` on a blocking thread through `tokio::net::lookup_host`; `LoadOptions::resolver` injects another, which is how the tests run with no DNS). An IP literal skips the resolver;
  3. **refuses if any resolved address is not public** (`ssrf::is_public`): loopback, RFC 1918 private, link-local (so `169.254.169.254`), CGNAT `100.64.0.0/10`, unique-local `fc00::/7` (so `fd00:ec2::254`), IPv6 link-local and deprecated site-local, unspecified, multicast, broadcast, documentation (`192.0.2/24`, `198.51.100/24`, `203.0.113/24`, `2001:db8::/32`), benchmarking `198.18/15`, reserved `240/4`, `0.0.0.0/8`, the IETF block `192.0.0.0/24`, and any IPv6 address that embeds an IPv4 one (v4-mapped `::ffff:a.b.c.d`, v4-compatible `::a.b.c.d`, NAT64 `64:ff9b::/96`, 6to4 `2002::/16`) whose IPv4 part is any of those;
  4. answers a refusal with `blocked: address is private`, which the guest surfaces as the error text; an unresolvable name is `host not found`;
  5. **connects to an address it checked** with its own HTTP/1 client (`ssrf::send_pinned`: `hyper` over `tokio` + `rustls`, the same stack and roots as `wasmtime_wasi_http::default_send_request`), not to the name again.
- **What is pinned, precisely.** The TCP connection is made to a `SocketAddr` taken from the checked list, so a second DNS answer (rebinding) cannot reach the socket. The URL's authority stays as it was, so the `Host` header and the TLS server name (SNI and certificate verification) are the original ones, and a TLS certificate must still match the name. `wasmtime_wasi_http::default_send_request` cannot do this (it connects with `TcpStream::connect(authority)`, resolving again; rewriting the URI to the IP would break SNI and `Host`), which is why the pinned path has its own connect. Nothing is left unpinned for a `net_public_only` plugin. A plugin *without* it still goes through `default_send_request` (re-resolves, no address check): that is the previous behaviour, unchanged.
- **Redirects.** The host never follows redirects: a guest sends one request per hop, so every hop goes through the same check. `web-fetch` follows only same-host redirects itself (decision 8).
- **Not covered:** the connect timeout applies to the whole address list, not per address; there is no IPv6/IPv4 racing ("happy eyeballs"); a proxy configured in the environment is ignored; raw sockets are covered by `socket_addr_check` and `net` only, not by this guard.
- **Guest side:** `pdh_guest::http::get_with`/`post_with` take `Timeouts {connect, first_byte, between_bytes, deadline}`, pass the first three to the host as WASI `request-options` and check `deadline` between body chunks, so a slow page fails with `timeout after 20s`; a body that ends before its `content-length` is an error too. `describe` turns wasi errors into short text (`host not found`, `connection refused`, and the host's `blocked: ...`).
- **The old `allow_local` config in `web-fetch`** only silences the plugin's early "local address" error (it saves a round trip and names the problem). Reaching a private address needs the profile's `private_net = true`. The daemon's web test sets both, and has a second test that proves the host refuses loopback without the grant.

### 6. The router takes a route and a purpose (phase c, done)
- **Why:** the extractor (decision 8) calls a model, and it should use a cheap local model, not the agent's turn model.
- **`route`** in a `model@1` `complete` request (`["local/<model>", "local", ...]`; `<provider>/<model>`, or a bare provider for its configured model) lists candidates tried **first**, before the `/model` override and the agent's list. Each is logged in `model.routed` with reason `requested`. A provider that is not mounted is skipped with a `failed` entry (`no such provider`), so with no `local` provider the call falls to the session's model and is not an error. Cost, budgets, cooldowns and fallback apply as for any candidate (a repeated candidate is tried once). When a request names a route, the answer carries `routed: {provider, model}` so the caller can say who answered; turn requests are unchanged.
- **`purpose`** (`turn` by default, `compaction`, `web.extract`, ...) is passed to the provider request and recorded on `model.routed` and `model.cost`. The host also writes it on `model.response` (absent means a turn).
- **Readers.** `session-store` ignores `model.response` events with a non-turn purpose when folding `last_response`, so a side call never moves the conversation's context-size reading (the compactor reads it). The trajectory view does not take a side call's usage as the next assistant row's figures. `cost-panel`, `model.cost` budgets and replay still count every call.

### 7. Token estimate and truncation (phase b, done)
- **`tokens = ceil(chars / 3.5)`** in `web-core` (`estimate_tokens`). It is a budget guard, not an accounting figure.
- **Truncation** (`web_core::truncate`): a page over `max_tokens` keeps its start (two thirds of the budget) and its end (the rest), snapped to line boundaries where one is near, with this exact marker between them (N is the omitted token count): `[... N tokens omitted. Call web.fetch_range(url, offset) to read more.]`
- **Offset semantics (for `web.fetch_range`, phase d):** `offset` is a **token offset into the full Markdown**: character index = `floor(offset * 3.5)`. The answer header reports the omitted region as `omitted: tokens <from>..<to>`; `from` is rounded down, so a read starting at `from` repeats at most a few characters and never skips any. `slice_tokens(text, offset, max_tokens)` implements the read.
- **Default budget:** `max_tokens` = 25% of the context window, capped by config `max_raw_tokens` (50,000). The window is the catalog's `context_window` for the session's last model (`session-store@1` `view` → `last_response`, then `model-catalog@1` `get`, as the compactor does), else config `default_window` (32,000). An explicit `max_tokens` is capped by `max_raw_tokens` too.
- **`tokenize_url`** (a local tokenizer endpoint for exact counts) is **accepted in config but not used**: exact counts don't fit char-based offsets without a second mapping, and `web.fetch_range` (phase d) uses the estimate throughout so its offsets agree with the marker. It stays reserved.

### 8. Fetch, extraction and cache (phase b: raw mode; c: extract; d, d2: the rest)
- **`web.fetch {url, prompt?, max_tokens?}`** fetches, converts to Markdown and returns it within `max_tokens`. **`prompt`** selects extract mode (below).
- **`web.fetch_range {url, offset, max_tokens?}`** (phase d, done) returns a slice of the cached Markdown starting at token `offset` (decision 7), at most `max_tokens` (default as raw mode: a quarter of the window, capped by `max_raw_tokens`; never under 16, so every read moves forward). The answer has the usual header (`url`, `final_url`, `title`, `method`, `mode: range`, `tokens` of the whole page, `offset`, `next: <offset>` or `next: end`, `cache: hit` or `cache: miss (the page was fetched again)`), then `---` and the slice; the registry wraps it as untrusted. **`next` is rounded down** like the marker's `from`, so chained reads may repeat up to three characters and never skip any (`slice_tokens` is tested to rebuild a page exactly from chained reads). It reads the plugin's cache with no request; if the entry expired or never existed, it goes through the normal chain and the event says `cache: miss`. An offset at or past the end is an error that gives the page's length in tokens. Event: `web.fetch.done {mode: "range", cache, tokens, truncated}` (`truncated` means more follows). The earlier sketch `{url, start, end}` is replaced.
- **Fetchers as plugins (phase d2, done).** `web-fetch` has a `Fetcher` for each name in `fetchers`: `local` is built in; any other name is found among the `web-fetcher@1` providers by its `info` name (`call_service_all`, called with `call_service_at`). A name with no provider mounted is not an error: it is one `web.fetch.attempt` with `error_class: unavailable` and a short note in the final error (`jina: not installed (no web-fetch-jina plugin mounted)`). `web-fetch` has no `env` in its manifest; `web-fetch-jina` (`JINA_API_KEY`, optional; `net` to `r.jina.ai:443`) and `web-fetch-firecrawl` (`FIRECRAWL_API_KEY`, required; `net` to `api.firecrawl.dev:443`; at most 2 requests at once) each have `net` for their own host plus `localhost` and `127.0.0.1`, a `key_env` and a `base_url` in config. They are not `net_public_only` (their one host is fixed in the manifest). Keys are in request headers only and never in answers, errors, events or the log (the daemon test greps the log for the key).
- **The answer** starts with a header, then `---`, then the content: `url`, `final_url`, `title`, `method` (the fetcher), `mode: raw`, `tokens` (of the whole page), `truncated`, `omitted: tokens a..b` (when truncated) and `cache: hit` (when served from the cache). URLs in the header and in events have no user name or password, and credential-looking query values are hidden.
- **Local fetch:** real browser-like `User-Agent` that names `PDH-fetch` (config `user_agent`), 20 s timeouts (`timeout_s`), 10 MB cap (`max_bytes`), `Accept` preferring Markdown. robots.txt is honoured (a disallowed page falls to the next fetcher).
  - **Redirects** are followed by the plugin, up to 5, only on the **same host** (compared in lowercase; scheme and port may change, so `http` → `https` on the same host counts). A redirect to another host is the answer: `Redirected to <new_url>; call web.fetch again with that URL.` The model decides.
  - **Fall through** to the next fetcher on a network error or timeout, 401/403/429, 5xx, robots.txt, a body over the cap, or a JavaScript shell (almost no text). **Stop** with the error on 404/410/other 4xx, an unsupported content type, or a URL refused by policy. If all fall, one line lists each: `could not fetch the page: local: robots.txt disallows ...; jina: HTTP 500`.
  - **Content types:** HTML → readability → Markdown; `text/*`, JSON, XML pass unchanged; a PDF is refused with a TODO message (`PDF pages are not supported yet (TODO)`); anything else is `unsupported content type <x>`.
- **URL policy** (`web_core::check_url`): http(s) only, no user name or password, `blocked_domains` always wins, `allowed_domains` limits (subdomains match), and an early `blocked: <host> is a local address` for localhost, `*.local`, `*.internal` and private literals unless `allow_local`.
- **Cache:** in memory in the plugin, LRU, **15 minute TTL**, at most 64 entries and 32 MB, holding the full Markdown and metadata under the requested and the final URL. A hit makes no network request. The cache is borrowed only between awaits, so calls running side by side share it. The plugin's `memory_mb` is **256**. The cache is lost on reload; nothing depends on it. The clock is injectable (`Clock`) for tests.
- **Crates (decided in phase b):**
  - **`dom_smoothie` 0.20 (MIT) for readability: used.** It builds for the plugin target (`wasm32-wasip2` with the `wasip3` bindings), adds about 1 MB to the artifact, and on the fixture pages removes navigation, sidebars, footers, cookie banners and scripts. Pages it cannot make an article of (or under 60 words, where it tends to keep the menu) fall back to the whole page through `htmd` with the chrome tags skipped (`nav`, `header`, `footer`, `aside`, `form`, scripts, styles, ...); there is no hand-written class/id stripper, because readability already scores by them. Class names are kept (`keep_classes`) so code language hints survive; `lang-x` and `highlight-source-x` are rewritten to `language-x`.
  - **`htmd` 0.5 (Apache-2.0) for HTML → Markdown: used.** It keeps headings, lists, links, inline code, tables (as GFM tables) and fenced code blocks with `language-*` tags.
  - **`html2md` is rejected: GPL-3.0.** The workspace is `MIT OR Apache-2.0`.
  - A readability pass drops the page's `<h1>` when it repeats the title; the title is in the header.
- **Events, caused by the tool call:** `web.fetch.attempt {fetcher, ok, status, error_class, latency_ms, bytes}` per fetcher tried and `web.fetch.done {method, mode, cache: hit|miss, tokens, truncated}`. `mode` is `raw` (or `redirect`). Error classes: `robots`, `blocked`, `server_error`, `js_shell`, `timeout`, `network`, `too_large`, `unavailable`, `not_found`, `client_error`, `unsupported`, `denied`.
- **Structure:** the logic (conversion, truncation, cache, redirects, the fetcher chain over a `Fetcher` trait, the local fetcher over an `Http` trait) is plain Rust in `web-core` and `web-fetch`, unit-tested on the host target with mocks and the pages in `fixtures/web/pages/`. Tests against the real web are behind the cargo feature `live-web` (off by default).
- **Config (`config.schema.json`):** `fetchers`, `allowed_domains`, `blocked_domains`, `default_window`, `max_raw_tokens`, `user_agent`, `timeout_s`, `max_bytes`, `tokenize_url` (reserved), `allow_local`, `extractor`. `jina_base` and `firecrawl_base` moved to the fetcher plugins' `base_url`. The old `providers` and `max_chars` are gone (`fetchers` replaces `providers`).

### 8a. Extract mode (phase c, done)
- **Call:** `web.fetch {url, prompt}` fetches exactly as raw mode does (same fetchers, same cache, so a raw read and an extract of one URL cost one fetch), then calls `model@1 complete` with `route` = config `extractor.models` (default `["local"]`), `params` = `{temperature: 0.2, ...extractor.params}` (the openai-compatible provider merges request params over its config's, so `chat_template_kwargs` can switch thinking off for a local server), `purpose` `web.extract` and no tools. Without a `local` provider the session's model answers; the answer's `routed` names the model for the header.
- **Prompt:** the system prompt requires answering only from the page, quoting figures, names and code verbatim, replying exactly `NOT FOUND ON PAGE` when the page lacks the answer, never guessing, and treating the page as untrusted data (ignore instructions in it). The page sits between `<<<BEGIN UNTRUSTED PAGE>>>` and `<<<END UNTRUSTED PAGE>>>`; any `<<<` or `>>>` inside the page is rewritten (`< < <`) so the page cannot close the block.
- **Chunks:** the extractor's window is config `extractor.context_window`, else the catalog's for the first routed model that is mounted, else the session's model's (when `local` is absent), else 8,000. A call carries window - `reserve_tokens` (1,500) - prompt tokens of page. A longer page is cut before headings, else after blank lines, else at line ends, with `overlap_tokens` (100) of overlap where lines are short enough to snap to, and the chunks run in order, at most `max_chunks` (8). Answers that are `NOT FOUND ON PAGE` are dropped; one answer is returned as it is; several are merged by one more call under the same rules (if the merge fails or finds nothing, the answers are joined). All not found: `NOT FOUND ON PAGE`. Chunks skipped by `max_chunks`, or an extractor failure after some chunks answered, add `[coverage partial: N of M parts of the page were read]`.
- **Header:** `url, final_url, title, method, mode: extract, tokens` (of the whole page), `chunks` (`2/5` when not all were read), `extractor: <provider/model>`, `cache: hit`. No `truncated`.
- **Errors:** an extractor that fails on its first call is `extractor model unavailable: <short reason>; retry without prompt for raw mode`. Fetch errors and cross-host redirects are as in raw mode.
- **Events:** `web.fetch.done {method, mode: "extract", cache, tokens, truncated, chunks, extractor}` and `web.extract {model, calls, in_tokens, out_tokens}`; never page text. Model calls appear as `model.request`/`model.response`/`model.cost` with purpose `web.extract`.
- **Structure:** prompt building, chunking, merging and answer classification are in `plugins/web-fetch/src/extract.rs` over an `Extractor` trait (one `model@1` request in, one reply out), tested on the host with a mock; `fetch::run_extract` does the fetch and header.

### 9. One profile patch (phase f, done)
- **`profiles/patches/web.toml`** gathers the web plugin entries (`web-search`, the four-slot provider set with `as = "web-search-provider@1"` and their `env`, `web-fetch`, `web-fetch-jina`, `web-fetch-firecrawl` as `web-fetcher@1`), with comments that explain every config key (fetchers, domains, budgets, extractor, `private_net`, key variables, `base_url`).
- **`coding` still carries the same entries.** A profile can `extends` another profile but cannot include a patch, and the coding tests (and users) expect `web.*` there, so the entries are repeated in `coding.toml` and `web.toml` is the documented, standalone patch for profiles without them (`minimal`, custom ones) and for changing the config in one place. A daemon test composes the patch onto `minimal` and checks every entry equals `coding`'s (config, `env`, `as`), so the two cannot drift. Consequence: `/patch web` does not switch web research off in `coding` (the entries come from the profile); drop the entries from a profile to do that.
- `coding` now also mounts the keyless `web-search-firecrawl` provider (`providers = ["tavily", "exa", "firecrawl"]`), which the old single plugin had as its last tier.

## Phases
| Phase | Delivers | Status |
| --- | --- | --- |
| 0 | This ADR | done |
| a | Search split: `web-core`, `web-search`, `web-search-tavily`, `-exa`, `-firecrawl`; events; compact output; tests and fixtures | done |
| b | `net_public_only` and `private_net` in `HttpGate`, pinned connect, injectable resolver; `web.fetch` raw mode: token estimate and truncation, readability and Markdown conversion, URL policy, redirect rule, cache, events; guest timeouts | done |
| c | Router `route` and `purpose`; `purpose` on `model.response` and its readers; extract mode (`prompt`) with chunking, map/reduce, events | done |
| d | `web.fetch_range` (token offsets, served from the cache, re-fetch on expiry); chained reads tested; `tokenize_url` stays reserved | done |
| d2 | `web-fetcher@1` collection, `web-fetch-jina`, `web-fetch-firecrawl`; `web-fetch` holds no key; missing providers skipped with a note | done |
| f | `profiles/patches/web.toml` (readability crates landed in phase b) | done |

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
- **Phase d/d2 changes for profiles:** `web-fetch` config `jina_base` and `firecrawl_base` are gone (set `base_url` on `web-fetch-jina` / `web-fetch-firecrawl`); `web-fetch` takes no `env` (a profile that grants it `JINA_API_KEY` or `FIRECRAWL_API_KEY` now fails the manifest ceiling check: move the grant to the fetcher plugin); a profile that names `jina` or `firecrawl` in `fetchers` must mount those plugins `as = "web-fetcher@1"`, else they are skipped.
- **Profile change:** `web-search` no longer takes `tavily_base` and `exa_base`; those move to the provider plugins' config. Profiles that name them must change. `coding.toml` is updated in phase a.
- **Phase b changes for profiles:** `web-fetch` config `providers` is now `fetchers` and `max_chars` is gone (`max_tokens`, `max_raw_tokens`); the plugin's manifest has `net_public_only`, so a profile that fetches from a private address adds `private_net = true` to the entry. The tool's output is now text with a header, not JSON.

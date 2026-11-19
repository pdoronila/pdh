# 0004: Observability and replay

Status: accepted (Phase 4, 2026-11-03)

## Context

The session log is PDH's only source of truth. By Phase 3 it worked, but:
- it grew with every streamed token;
- it stored large payloads inline;
- it recorded whatever a tool read, secrets included, in plain text;
- it could only be inspected as raw JSON.

Phase 4 adds the write-path safeguards and the tools to inspect, export and replay sessions.

## Decisions

1. **Write path, inside `pdh-log`.** `JsonlSink::append` runs **redact → offload → hash → write**:
   - **Redact:** `Redactor` covers API key formats (OpenAI, Anthropic, OpenRouter, GitHub, GitLab, Slack, AWS, Google), JWTs, `Bearer` tokens, PEM private keys, `.env`-style `KEY=value` with secret-looking keys, extra regexes from the profile's `[redaction]` table, and known values registered at runtime. Each secret becomes `[REDACTED:<kind>:<h>]`, where `h` is a blake3 *keyed* hash; the key is `$PDH_HOME/redaction.key`, mode 0600. Equal values give equal markers, so replay can tell whether a value changed, but short values can't be brute-forced from the log.
   - **Known values:** the daemon registers the value of every env var a profile grants. `credentials@1` (Phase 9) will use the same `Redactor::add_known` hook.
   - **Offload:** while a payload serializes to more than 8 KB, its largest subtree goes to `<session>/blobs/ab/<blake3>` and is replaced by `{"$blob", "bytes"}`. Top-level scalars (`call_id`, `status`, …) stay inline, so filtering works without hydrating.
   - **Hash:** the chain covers the stored form. `verify_blobs` checks that every blob exists and matches its hash; `pdh log verify` runs both checks.
   - **Kernel wiring (the only kernel changes):**
     - `KernelBuilder::redactor` and `blob_threshold` (blobs are on by default);
     - `Kernel::log_stats()`;
     - the bus now dispatches the *redacted, blob-inlined* event while the log stores the offloaded one. Subscribers (session-store, transcript, plugins) never see `$blob` refs, and nothing on the bus carries a secret.

2. **Redaction reaches the model's view.**
   - The session store folds bus events, so a later model step sees a tool's result as redacted. A secret a tool read is not sent back to the model in later turns.
   - The step that made the call still gets the raw value directly from `dispatch`.
   - We accept this: re-sending secrets to a provider is worse than a model occasionally seeing a marker.

3. **`model.chunk` batching.**
   - The WASM model adapter collects text and thinking and emits one `model.chunk {text, thinking, chunks: n}` per batch window (50 ms; `HostConfig::chunk_batch`, overridable with `PDH_CHUNK_BATCH_MS`, where 0 means unbatched). Tool-call chunks flush the batch and go out on their own.
   - `model.request` / `model.response` now carry `model` and `provider`.

4. **`session.started`** records the profile, the workspace and, per slot, the source, config (redacted), plugin id and artifact hash. Replay and export use it; logs that predate it need `--profile`.

5. **Index (`pdh-index`).**
   - **Storage:** SQLite (bundled, FTS5) at `<session>/index.sqlite`.
   - **Tables:** `events(seq, ts, topic, source, call_id, cause)` plus a contentless FTS5 table over every string in the hydrated payload (capped at 64 KB per event).
   - **Updates:** incremental from the last byte offset. It rebuilds when the log no longer continues the indexed chain, checked by seq and `prev_hash`. Deleting the index loses nothing.

6. **`pdh log`.**
   - **Commands:** `tail [-f]`, `tree [<call_id> | --turn n]`, `list` (topic glob / plugin / call_id / since / limit / `--json`), `search` (FTS5), `stats`, `verify`, `export`.
   - **Trees:** built from `cause` links plus `call_id`. The loop's own `session.*` records are left out of call trees.

7. **OpenTelemetry (`pdh-otel`).**
   - **Spans:** session → `pdh.session`; turn → `invoke_agent pdh`; model call → `chat {model}` (Client); tool call → `execute_tool {name}`. Policy, approval and start are span events on the tool span.
   - **Attributes:** `gen_ai.operation.name`, `gen_ai.provider.name`, `gen_ai.request.model`, `gen_ai.usage.{input,output}_tokens`, `gen_ai.usage.cache_read.input_tokens`, `gen_ai.response.finish_reasons`, `gen_ai.tool.{name,call.id,type}`, `gen_ai.agent.name`, `gen_ai.conversation.id`.
   - **Why the names are spelled out locally:** the GenAI conventions moved to their own repository and the Rust semconv crate deprecates its copies.
   - **IDs:** deterministic (trace from the session id, spans from seqs). Spans are built as `SpanData` and sent with the OTLP/HTTP protobuf exporter. (Since ADR 0015: plain span data sent as OTLP/HTTP JSON, so it also builds for WASM.)
   - **Offline:** `pdh log export <session> --otlp <url>` works on any past session.
   - **Live:** the `otel-exporter` slot (a WASM plugin since ADR 0015) only reads the log. It exports at each `session.turn.finished`, resending the root span with an updated end, and unloading it can't affect the log.

8. **Replay (`pdh replay`).**
   - **Profile:** comes from `session.started` or `--profile`. `--swap slot=profile.toml` takes a slot from another profile; `model@1=` means slot `model`.
   - **Tools:** by default the tool-registry runs in replay mode. Recorded results are matched once each by tool name and input. The lifecycle is logged and marked `replayed`, and calls that were never recorded return an error marked `diverged`, so the new model sees it went off script.
   - **`--live-tools`** runs tools for real, and only in an explicitly given `--workspace`.
   - **Diff:** per turn, an LCS-aligned tool-call sequence and a line diff of the final answer, plus steps and tokens.

## Measurements

`cargo run --release -p pdh-daemon --example log_overhead` (Apple silicon, release build, scripted model). Two runs agreed within noise:

| turn | batching | events | log bytes | blob bytes | append time | model.chunk |
| --- | --- | --- | --- | --- | --- | --- |
| sample-repo fix (4 model calls, 3 tools) | off | 70 | 39.6 KB | 0 | ~0.7 ms | 32 |
| sample-repo fix | 50 ms | 45 | 29.8 KB | 0 | ~0.6 ms | 7 |
| 5,000-word streamed answer | off | 5,005 | 2.04 MB | 44 KB | ~24 ms | 5,000 |
| 5,000-word streamed answer | 50 ms | 6 | 4.3 KB | 88 KB | ~5 ms | 1 |

Append time covers redaction, blob offload, hashing and the buffered write; fsync happens on flush, not per event.

- **Per event:** overhead is about 4–20 µs on small events. Large payloads cost more (around 1 ms for a 44 KB chunk going to a blob).
- **Batching** cuts log volume about 470× on a long stream.
- **Real models** stream over seconds rather than all at once, so expect about 20 chunk events per second of streaming rather than one per turn.

## Consequences

- Session directories now contain `blobs/` and, after the first `pdh log list`/`search`, `index.sqlite`.
- Test fake secrets are assembled at runtime from fragments, so no credential-shaped literal sits in the repo, which would trip GitHub push protection.
- Not done yet:
  - redaction of secrets in plugin config shown in `session.started` relies on the same patterns;
  - nothing else outstanding: `pdh log export` was checked against a live Jaeger (`jaegertracing/jaeger`, OTLP/HTTP on 4318) with a real Command Code session (15 spans, depth 3, recognized by Jaeger's GenAI view).

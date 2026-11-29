# 0036: Faster session loading, and an archive for old sessions

Status: accepted (2026-11-29). See **As built** at the end. Builds on ADR 0013 (upgrade handoff resumes sessions), 0014 (UI plugins replay history), 0017/0033 (views), 0023 (main session, sidebar), 0024 (Settings).

## Context
Opening a session after a GUI restart took a long time, and the home keeps every session ever made in `session.list`.

### Measurements (before)
All numbers are from the debug build the daemon runs from (`target/debug/pdh daemon`), on copies of real sessions in a temporary `PDH_HOME` (never `~/.pdh`), with the wasmtime cache copied so plugin compiles don't count. `crates/pdh-client/examples/open_timing.rs` times an open the way a client does: `session.attach {from_seq: 0}`, the backfill, the transcript fold. The daemon logs each resume step at `PDH_LOG=pdh_daemon=debug,pdh_wasm_host=debug`.

The largest session (`01a2236c`) has 38,977 events: 22,583 `tool.call.output`, 4,452 `model.chunk`, 2,353 `ui.view.updated`. Its log is 22 MB, its blobs 576 MB. The blob bytes by topic were 936 MB in `ui.view.updated` (each re-render of the trajectory view logs its whole tree) and 100 MB in `model.request`.

Resuming it (`Sessions::resume`, before the attach answers):

| Step | Time |
|---|---|
| open the log (hash-chain verify) | 1.5 s |
| plugin loads and mounts (40 slots) | ~1.5 s |
| pipeline plugin mount (reads the log for `pipeline.*`) | 24.7 s |
| cost-panel UI history (whole log, then filtered) | 22.7 s |
| trajectory UI history (same; after the reply) | 25.2 s |
| queue restore (whole log, for `session.queued`) | 21.7 s |
| **attach reply** | **70.5 s** |

Every one of the slow steps read the whole log **hydrated**: each blob loaded and parsed, about 1 GB, only to keep a handful of topics.

The backfill then sent every event hydrated. 7,693 events (112 MB of JSON) in, the connection's queue (8,192 messages) overflowed and the daemon dropped the client as lagged. The GUI reconnects and re-attaches every session after a lag, so a long session's open never finished cleanly.

The client fold is cheap (47 ms for those 7,693 events). The GUI's layout was not. The chat laid out every step of every turn on each frame, and it lays out again with each streamed event. A GPUI timing test (`timing_opening_a_long_session`, ignored, fed the dumped backfill) measured, for the same session:

| | First frame | Each frame after |
|---|---|---|
| 1,654 events (1 turn) | 26 ms | 45 ms |
| 4,494 events (5 turns) | 87 ms | 148 ms |
| 10,582 events (11 turns, ~600 tool calls) | 224 ms | 407 ms |

Listing: the first `session.list` after a daemon start reads every log's metadata. For the home's 134 sessions (226 MB of logs) it took 4.3 s; later lists use the cache (5 ms). The daemon does not resume sessions at startup (only an upgrade takeover resumes the ones that were loaded), so that was already lazy.

## Decisions
1. **Readers hydrate only what they keep.** `scan_events(log, from, keep)` parses each line and hydrates blobs only for events `keep` accepts. The queue restore keeps `session.queued`/`session.unqueued`, the pipeline engine `pipeline.*`. A UI plugin's `History` now takes a filter: the pump passes the plugin's subscriptions (and "not its own events"), and gets the last seq read back, so live events still dedupe.
2. **A compact backfill.** `session.attach {compact: true}` (and `log.read {compact: true}`) fold the backlog for display:
   - a run of consecutive `model.chunk` events becomes one;
   - a call's `tool.call.output` events become one, at the last one's place;
   - only each view's latest `ui.view.updated` is kept;
   - `model.request` payloads keep their blob references.

   Merged events carry the last seq they stand for, so seqs still increase and `from_seq = last + 1` continues. The transcript a client folds is the same: a unit test, a daemon test and a comparison on three real sessions (`PDH_COMPARE=1` in the probe) check it. The GUI and the TUI attach compact; the flag defaults to off, so the full stream stays available to anything that wants it.
3. **The backlog waits for room.** The backfill is finite and read by the daemon, so it is sent with `send().await` instead of `try_send`; only the live stream can count as lag.
4. **The chat draws its newest 80 steps** (a turn's message and each of its items are one step). Older turns wait behind "Show earlier (n more steps)", which adds 80 each time. A partly drawn turn shows its message and a note of how many of its steps are hidden.
5. **Archived sessions.** A file `sessions/<id>/archived` (`{at, by: user|auto}`) marks a session archived. It stays on disk with its log, blobs and search index.
   - `session.list` skips it without reading its log. Attaching (resuming) refuses it with the new code `ARCHIVED` (-32006), and so does anything that resumes through `Sessions::resume` (`sessions.send` from the main session). `log.read` still reads it, which is what the read-only view uses.
   - `session.archive {session_id}` closes it if loaded and marks it and its subagent sessions. A session (or subagent) with a turn running or an approval waiting is refused (`BUSY`), as is the main session.
   - `session.unarchive {session_id}` removes the marks; the session then attaches and continues as before.
   - `session.archived {query?, limit?}` lists archived sessions, most recently active first, as `ArchivedSession {info, archived_at, by, hits}`. A query keeps sessions whose title, workspace or id contains it (any case), or whose FTS index matches it (`hits`, up to 5 each).
6. **Expiry.** Settings → General → Archive sets `archive_after_days` in settings.toml (default 14; 0 never). A minute after the daemon starts, and hourly, it archives top-level sessions whose last **activity** is older than that. Activity is the last `session.user` or `session.turn.*` event, not the last event: a restart or upgrade resumes sessions and logs `session.started`, which would otherwise keep everything looking active. Never archived this way: a running or waiting session, one whose log says it is mid-turn, a subagent (it goes with its parent), the main session. Changing the setting sweeps at once.
7. **GUI.** Sidebar rows get ⊟ (archive now) beside ✎ and ✕, and the Sessions list ends with "⊟ Archive". The Archive page (in place of the chat, like Settings; Escape closes it) has a search field and rows with title, folder, last activity, turns and when and how it was archived, plus up to two matching snippets. **Open** folds the session's compact `log.read` into the chat without attaching it; a bar in place of the prompt says it is read-only and offers **Restore**. **Restore** unarchives; when the session is open read-only, it then attaches from where the fold ended.
8. **TUI.** `/archive` archives the session, `/archived [query]` lists the archive (numbered) in the status line, and `/unarchive <n|id>` brings one back.

Not done:
- **Skipping the hash-chain verify on open** (1.5 s in debug, far less in release). Trusting a checkpoint would weaken tamper evidence at open.
- **UI-plugin state snapshots.** With decision 1 the trajectory replay dropped from 25 s to 4.8 s (it subscribes to most topics, and it runs after the attach reply). A snapshot is the next step if that matters.
- **Not logging an unchanged view tree.** The trajectory view logs its whole tree each re-render, which is most of a long session's disk use. Skipping identical trees would save disk, but it changes what the log records, so it is left for its own decision.

## Measurements (after)
Same sessions, same build profile.

| Session | Attach reply (cold resume) | Backfill | Events, bytes | Warm attach (GUI restart, daemon up) |
|---|---|---|---|---|
| 01a2236c (38,977 events) | 70.5 s → **4.5 s** | lagged → **0.3 s** | 10,582, 11 MB | lagged → **0.5 s + 0.3 s** |
| 01a21bb3 (21,750 events) | — → **2.5 s** | 0.2 s | 4,494, 7 MB | 0.3 s + 0.2 s |
| 01a21ad5 (12,916 events) | — → **1.8 s** | 0.08 s | 1,654, 3 MB | 0.2 s + 0.07 s |

Resume steps of 01a2236c after: session started 3.2 s (log open 1.5 s, mounts ~1.5 s), queue restore 0.4 s, cost-panel history 0.5 s, trajectory history 4.8 s (after the reply). The compact transcript equals the full `log.read` fold for all three sessions.

GUI, the same session's backfill (first frame / each frame after): 224 ms / 407 ms → **20 ms / 36 ms**; 87 / 148 → 27 / 47; 26 / 45 → 18 / 32.

Listing after a daemon start, the same 134-session home with an expiry of 2 days (the home has nothing older than 14 days of activity, so a shorter expiry shows the effect): 85 sessions (132 of 226 MB of logs) archive themselves, and the first `session.list` goes from 4.3 s to 1.75 s.

## As built
- Phases, each its own commit: 1 resume hydrates only what readers keep (`scan_events`, `History` with a filter); 2 the compact backfill and backlog backpressure (`server/backfill.rs`, `compact` on `SessionAttach` and `LogRead`); 3 the GUI's 80-step window (`transcript::window`); 4 archive, unarchive, the archive list and expiry (`server/archive.rs`, `archive_after_days`); 5 the GUI Archive (`clients/gui/src/archive.rs`, Settings → General → Archive); 6 the TUI commands; then expiry by activity (`Meta.active`).
- Tests: `server::backfill` unit tests; `crates/pdh-daemon/tests/archive.rs` (archive and restore round trip with search, read-only `log.read` and refusal to attach; a waiting session refused; expiry archives stopped and idle loaded sessions and a new daemon lists neither; the setting; a compact backfill folds to the same turns); `meta_tests::a_resume_is_not_activity`; GPUI tests for the chat window, the sidebar ⊟, the Archive page (search, Open read-only without attach, Restore attaches, Escape) and the setting; a TUI test for the three commands.
- Timing tools: `examples/open_timing` (`PDH_COMPARE`, `PDH_DUMP=<dir>`, `PDH_RAW`, `--list`) and the ignored GPUI test `timing_opening_a_long_session` (`PDH_GUI_TIMING_LOG`, `PDH_GUI_TIMING_ALL`).

# 0040 notes: daemon timings (instant startup, faster session loads)

Measured on a copy of the real home (`/Volumes/Burt/tmp/pdh-timing-home`):
settings.toml, workspaces.json, 33 sessions. The two big ones are
01a246d0 (the latest session, 31 MB, log 3 MB) and 01a2236c (598 MB with
blobs, log 22.8 MB, about 39k events). In the copy only, the `archived`
markers are removed and `archive_after_days = 0`, so session.list sees all 33
sessions and 01a2236c can be resumed. Driver: `crates/pdh-client/examples/open_timing`
with `PDH_LOG=pdh_daemon=debug` (the daemon's filter variable; its log is
`$PDH_HOME/daemon.log`). Script: stop daemon → list → open both (cold) →
list → open both (warm) → stop → start → list → stop.

"cold" = first attach after the daemon starts (the session is resumed);
"warm" = attach to the running session. `reply` = time until the attach
reply arrives; `backfill` = time to receive the compact backfill.

## Before

### session.list (33 sessions)

| build | first daemon start: first / again | warm daemon: first / again | second daemon start: first / again |
|---|---|---|---|
| debug | 640 ms / 1 ms | 9 ms / 5 ms | 628 ms / 1 ms |
| release | 93 ms / 0 ms | 8 ms / 5 ms | 91 ms / 0 ms |

### attach (open_timing <id>)

| build | session | cold reply | cold backfill | warm reply | warm backfill | events / bytes |
|---|---|---|---|---|---|---|
| debug | 01a246d0 | 1925 ms | 94 ms | 107–114 ms | 94 ms | 2302 / 3.1 MB |
| debug | 01a2236c | 4211 ms | 314 ms | 452–460 ms | 301–329 ms | 10686 / 11.4 MB |
| release | 01a246d0 | 786 ms | 14 ms | 22–36 ms | 14–16 ms | 2554 / 3.2 MB |
| release | 01a2236c | 993 ms | 56 ms | 89–94 ms | 51–52 ms | 10925 / 11.6 MB |

The very first debug run after a fresh build took 18.2 s for 01a246d0 (cold wasm
compile cache); that run is left out of the table, which shows the second run.

### daemon resume breakdown (debug log lines)

| build | session | log opened (hash chain verify) | plugins loaded+mounted (sum, 47 slots) | `resume: session started` | `resume: queue restored` |
|---|---|---|---|---|---|
| debug | 01a246d0 | 298 ms | 1239 ms | 1573 ms | 80 ms |
| debug | 01a2236c | 1468 ms | 1076 ms | 2588 ms | 382 ms |
| release | 01a246d0 | 31 ms | 648 ms | 729 ms | 10 ms |
| release | 01a2236c | 170 ms | 591 ms | 776 ms | 48 ms |

The slowest slots in release: catalog (113–124 ms), commandcode, web-fetch-*,
web-search-* (65–80 ms each). Slots load one after another today.
`resume: turns counted` is 0 ms because read_meta is already cached from session.list.

## After

Same home and script, built from this branch (meta.json removed before each
build's run, so "first daemon start" writes all 33 of them). Every run resumes
the two sessions, which appends events, so the logs are a little longer than
in "Before" (2302 → 3058 and 10686 → 11403 events).

### session.list (33 sessions)

| build | first daemon start (no meta.json): first / again | warm daemon: first / again | second daemon start (meta.json): first / again |
|---|---|---|---|
| debug | 664 ms / 1 ms | 20 ms / 7 ms | **10 ms** / 2 ms (before: 628 ms) |
| release | 102 ms / 0 ms | 9 ms / 6 ms | **5 ms** / 1 ms (before: 91 ms) |

### attach (open_timing <id>)

| build | session | cold reply before → after | cold backfill | warm reply | warm backfill |
|---|---|---|---|---|---|
| debug | 01a246d0 | 1925 → **1353 ms** | 115 ms | 115–117 ms | 99–104 ms |
| debug | 01a2236c | 4211 → **3354 ms** | 316 ms | 467–474 ms | 307–337 ms |
| release | 01a246d0 | 786 → **656 ms** | 17 ms | 36–57 ms | 19–21 ms |
| release | 01a2236c | 993 → **921 ms** | 55 ms | 68–108 ms | 52–55 ms |

### daemon resume breakdown (debug log lines), before → after

| build | session | log opened | plugins loaded+mounted | `resume: session started` | `resume: queue restored` (after: queue + offer + unstarted yes, one pass) |
|---|---|---|---|---|---|
| debug | 01a246d0 | 298 → 317 ms | 1239 → 758 ms | 1573 → 1140 ms | 80 → 91 ms |
| debug | 01a2236c | 1468 → 1489 ms | 1076 → 973 ms | 2588 → 2485 ms | 382 → 394 ms |
| release | 01a246d0 | 31 → 34 ms | 648 → 556 ms | 729 → 618 ms | 10 → 16 ms |
| release | 01a2236c | 170 → 178 ms | 591 → 609 ms | 776 → 792 ms | 48 → 57 ms |

"queue restored" now also covers the flush and the paused-turn scans that used
to run after it, unmeasured (two more whole-log scans, `open_offer` and
`close_unstarted_yes`). So the time is about the same as one of the old three passes.

### hash-chain verify (release, `target/release/pdh verify <log>`)

| session | log | events | wall time (3 runs) |
|---|---|---|---|
| 01a2236c | 23.0 MB | 39429 | 0.15–0.17 s |
| 01a246d0 | 5.0 MB | 7752 | 0.04 s |

This matches `session: log opened` (170–178 ms) on a resume of 01a2236c: in
release the verify is about 20% of a cold resume of the largest session. In
debug it is the biggest single cost (1.5 s).

## What each phase did, and what it didn't

- **Phase 1 (meta.json)**: works as intended. A restarted daemon's first
  session.list takes 5 ms (release) or 10 ms (debug) instead of 91 or 628 ms.
- **Phase 5a (concurrent loads, 8 at a time)**: debug gains 100–480 ms. Release
  gains little (−92 ms on one session, +18 ms on the other: noise). The
  per-slot log shows why: loads now overlap, but loads that take 60–80 ms alone
  (web-fetch*, web-search*) take 120–295 ms together and finish at the same
  instant. They are CPU-bound (component deserialization from wasmtime's disk
  cache, instantiation, guest init) and compete for the same cores, or wait on
  something shared in pdh-wasm-host. Not investigated further: pdh-wasm-host is
  outside this change. The next places to look are keeping instantiated plugins
  warm across a session's restart and lazy-loading rarely used slots.
- **Phase 5b (turn count from read_meta)**: no code change needed.
  `count_turns(log)` already is `read_meta(log).turns`, and `resume` has just
  called `read_meta`, so the count comes from the cache (`turns counted ms=0`
  in every run). It never read the whole log.
- **Phase 5c (one pass)**: queue restore (`Queue::wants`), `open_offer` and
  `close_unstarted_yes` (both `later::wants`) are merged into one
  `scan_events` pass with the union filter, after one `flush_log`. That is safe:
  the topic sets don't overlap (session.queued/unqueued vs session.user,
  session.turn.*, later approval calls), and `restore_pending` between the two
  later-uses only fills an in-memory map; it logs nothing that would change
  the pause the second use reads. Not merged: `open_offer` called from the
  paused-turn path (sessions.rs ~1203, a running session, not resume) and the
  log scan in `main_rotate.rs`. They run at other times, so there is nothing to share.

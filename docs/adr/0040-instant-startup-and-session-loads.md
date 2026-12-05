# ADR 0040: Instant startup and faster session loads

## Status

Accepted (2026-12-05). Builds on ADR 0036 (faster session loading, compact attach, archive), 0038 (the global host) and 0039 (workspaces).

## Context

After ADR 0036 a session opened in seconds rather than minutes, but a GUI start still felt slow:

- **The sidebar was empty until the first `session.list` answered.** A freshly started daemon read every log's metadata for that list: 628 ms (debug) or 91 ms (release) for 33 sessions, and seconds on a large home.
- **The chat was empty until the attach answered.** A cold attach resumes the session (log verify, about 47 plugin loads, the queue and paused-turn scans) before it replies: 1.9 s for the latest session and 4.2 s for the largest in debug (0.8–1.0 s in release).
- **`FindGlobal` competed with the chat.** The global host (ADR 0038) was found and attached on connect, at the same time as the session being opened, so the two resumes shared the daemon.

## Decision

1. **Persisted session-list metadata.** `sessions/<id>/meta.json` is `{version, read, meta}`: the `read_meta` result and how far into the log it read. `session.list` uses it when the log hasn't grown past `read`. A missing, unreadable, old-version or stale file falls back to reading the log, and the result is written back. A restarted daemon lists from these files.
2. **GUI boot cache.** `$PDH_HOME/gui-cache.json` keeps the last session list, workspaces, agents and profiles. A cold start draws the sidebar from it on the first frame, with every row shown stopped. Nothing is opened or attached until a live list arrives. The file is written at most every 2 s, and at quit, never in `--preview`.
3. **The first list is earlier.** `daemon.info` runs in its own task, and the first `session.list` is asked as soon as the connection is up, without waiting on it.
4. **`FindGlobal` after the current attach.** When a session is about to open, the global host is found and attached after that session's attach answers (or fails).
5. **Read before attach.** A session with no transcript yet is first read with `log.read {compact: true}` (a peek). The chat is drawn from that read, and the attach then continues from where it ended (`from_seq`). A message sent while the session is still opening is held, and goes once the attach answers.
6. **Read-ahead.** Once the current session has attached, the GUI peeks the 3 most recent top-level sessions in the background, one at a time, and never attaches them. Switching to one of them attaches it from where the peek ended.
7. **Transcript snapshots.** `$PDH_HOME/gui-cache/<id>.jsonl` (a header line `{version, session_id, next_seq}`, then the compact events) is kept for the current session and the 2 viewed before it, and written when the session changes and at quit. A session's events above 8 MB are not kept. At boot the last session's snapshot draws the chat before the daemon answers, and its attach continues from `next_seq`. The first live list checks it: a snapshot of a session that is gone, or one ahead of the session's head (rewound or recreated), is dropped, and the session is attached from the start. In memory, only the current session and the 6 most recently viewed or read keep their stored events. Their transcripts stay.
8. **Parallel plugin loads.** A session's plugins load 8 at a time and are mounted in profile order, so the mount order, and what depends on it, doesn't change (test `start_order`).
9. **Turns from metadata.** The resume's turn count already came from `read_meta`, which is cached, so this needed no change (`turns counted` takes 0 ms).
10. **One resume log scan.** The queue restore, `open_offer` and `close_unstarted_yes` share one `scan_events` pass with the union of their filters, after one `flush_log`. Their topic sets don't overlap, and nothing logged between them changes what the second one reads.
11. **Boot timings.** `PDH_GUI_BOOT_TIMING=1` prints one `boot: <ms> ms <milestone>` line on stderr for each of: first frame, sidebar populated, current chat populated, attach reply.

### Measurements

Taken on a copy of the real home (33 sessions; the archive markers were removed in the copy). `01a246d0` is the latest session (log 3 MB). `01a2236c` is the largest (log 22.8 MB, about 39k events, 598 MB with blobs). The driver is `crates/pdh-client/examples/open_timing` with `PDH_LOG=pdh_daemon=debug`. "Cold" is the first attach after the daemon starts (the session is resumed); "warm" is an attach to a running session. The "after" logs are a little longer, because every run appends to them.

**session.list (33 sessions)**

| build | first daemon start: first / again | warm daemon: first / again | second daemon start: first / again |
|---|---|---|---|
| debug, before | 640 ms / 1 ms | 9 ms / 5 ms | 628 ms / 1 ms |
| debug, after | 664 ms / 1 ms (writes meta.json) | 20 ms / 7 ms | **10 ms** / 2 ms |
| release, before | 93 ms / 0 ms | 8 ms / 5 ms | 91 ms / 0 ms |
| release, after | 102 ms / 0 ms (writes meta.json) | 9 ms / 6 ms | **5 ms** / 1 ms |

**attach (open_timing)**

| build | session | cold reply before → after | cold backfill | warm reply | warm backfill |
|---|---|---|---|---|---|
| debug | 01a246d0 | 1925 → **1353 ms** | 115 ms | 115–117 ms | 99–104 ms |
| debug | 01a2236c | 4211 → **3354 ms** | 316 ms | 467–474 ms | 307–337 ms |
| release | 01a246d0 | 786 → **656 ms** | 17 ms | 36–57 ms | 19–21 ms |
| release | 01a2236c | 993 → **921 ms** | 55 ms | 68–108 ms | 52–55 ms |

**Daemon resume breakdown (debug log lines), before → after**

| build | session | log opened | plugins loaded + mounted | `resume: session started` | `resume: queue restored` |
|---|---|---|---|---|---|
| debug | 01a246d0 | 298 → 317 ms | 1239 → 758 ms | 1573 → 1140 ms | 80 → 91 ms |
| debug | 01a2236c | 1468 → 1489 ms | 1076 → 973 ms | 2588 → 2485 ms | 382 → 394 ms |
| release | 01a246d0 | 31 → 34 ms | 648 → 556 ms | 729 → 618 ms | 10 → 16 ms |
| release | 01a2236c | 170 → 178 ms | 591 → 609 ms | 776 → 792 ms | 48 → 57 ms |

"Queue restored" now also covers the two paused-turn scans that used to follow it, so one pass costs about what one of the old three did.

**GUI boot (debug pdh-gui and daemon, `PDH_GUI_BOOT_TIMING=1`, latest session reopened)**

| run | first frame | sidebar populated | current chat populated | attach reply |
|---|---|---|---|---|
| cold daemon, no gui-cache.json | 222 ms | 2660 ms | 3059 ms | 4349 ms |
| warm daemon, gui-cache.json, no snapshot | 86 ms | **86 ms** | 2802 ms | 2909 ms |

The run with a snapshot wasn't measured. A snapshot is written when the session changes or at a clean quit, and the timing runs ended the GUI with a signal, which skips the quit hook. With a snapshot, the chat is drawn from the file on the first frame, by the same path as the sidebar.

**Hash-chain verify (release, `pdh verify <log>`)**: 0.15–0.17 s on 01a2236c (23 MB, 39k events) and 0.04 s on 01a246d0. That is under the ~200 ms bar, so verifying from a stored checkpoint is not pursued. It stays declined, as in ADR 0036. In debug it is the largest single resume cost (1.5 s).

## Consequences

- A restarted GUI shows its sidebar on the first frame, and, with a snapshot, its last chat. A restarted daemon lists sessions from meta.json in milliseconds.
- Opening a session no longer waits on its resume to draw the chat. The resume happens behind a read of the log, and the composer stays usable: what is typed meanwhile is sent once the attach answers.
- New files in the home: `sessions/<id>/meta.json` (rebuilt from the log whenever in doubt), `gui-cache.json` and `gui-cache/` (only a cache, safe to delete).
- A GUI that is killed rather than quit writes no snapshot, so the next start uses an older one or none. The stale check then drops one that is ahead of the log. One that is behind is only an earlier starting point, and the attach continues from there.
- Parallel plugin loads help debug builds (100–480 ms) but hardly change release. Loads that take 60–80 ms alone take 120–295 ms together.

### Follow-ups

- Parallel wasm loads contend in release: investigate pdh-wasm-host (shared locks, component deserialization from wasmtime's cache). Other options are keeping instantiated plugins warm across a restart and loading rarely used slots lazily.
- A Home/onboarding page (shown instead of an empty chat) is shelved.

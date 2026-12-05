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

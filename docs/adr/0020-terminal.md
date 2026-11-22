# 0020: Terminals in the daemon

Status: accepted (2026-11-22).

## Context

The design (docs/design.md, Daemon protocol and UI) has the TUI rendering shell output with a VT library, and every UI a client of the daemon protocol. But a shell has to live somewhere, and the two obvious places are both wrong: in a client, it dies with the window and the agent cannot reach it; in the agent, the person cannot watch it or type into it.

pumi reached the same split and put its terminals in the server, "so they survive the window closing". PID 1 of a shell is also the only thing that can say what it printed; a client that keeps its own PTY would have to duplicate that.

The kernel already has PTY-adjacent plugins (`host-exec@1` runs a one-shot command) and a plugin model where anything needing host access is native (ADR 0015, ADR 0016). What it lacked was a shell that outlives the call.

## Decisions

1. **A tab is the daemon's, one set per session.** The native plugin `terminal` (`pdh-terminal`, `pdh.terminal`) provides `terminal@1` and holds the tabs: a PTY, the shell process, a reader thread, and a screen. No state is in a client. So every client of a session sees the same tabs, and a client that reconnects rebuilds the visible screen from the log without asking anyone to re-run anything.
   - **Why native:** it spawns processes, which is host access. It shares nothing with `host-exec@1`, which is a one-shot command with a captured exit code; a shell is long-lived, interactive and rendered.
   - **The screen** is a `pdh_vt::ScreenHandle` per tab (the `pdh-vt` crate, which the clients draw from too), so `read` and the client's rendering agree on what is on the screen and what is in scrollback.
   - **Unloading the plugin kills every shell**, and so does ending the session.
2. **`terminal@1` is the service; `terminal.*` is its client face.** The protocol methods `terminal.open`, `.input`, `.run`, `.resize`, `.close` and `.list` carry the `session_id` and are routed by the daemon to the session's `terminal@1` through `Session::call_service` (`crates/pdh-daemon/src/server/conn.rs`). A client never talks to the plugin directly, and the plugin has no protocol of its own.
   - **There is no `terminal.read` over the protocol.** Reading a screen is what a tool does (decision 3); a client draws from `terminal.output` events and needs no such call.
   - **The driver names the service optionally.** The daemon answers `terminal.*` through the driver's `Context`, so `Context::inject` requires the service to appear in the driver manifest's `require` or `optional`. It is `optional`: `dependents()` keys remount ordering on `require` alone, and a profile with no `terminal` slot must still mount its driver — it then answers `NotReady("no terminal@1 provider")` instead of refusing to start a session.
   - **`terminal.run` opens a tab when it has none**, so a ▶ on a suggested command works before any tab exists.
3. **The agent uses the same tabs, through tools.** The plugin also provides `tool@1`: `terminal.open`, `.list`, `.read`, `.send`, `.run`, `.close`. These go through the tool registry like every other tool, so policy sees them, approvals apply, and each call is a `tool.call.started` record. The agent sees the user's tab and vice versa; `terminal.list` and `terminal.read` exist partly so it can look before it types.
   - **A ▶ over the protocol is not a tool call.** It is the person's own click on their own machine, so it runs with no policy and no approval. That is why it is a separate path (decision 2), not a tool `call` the GUI makes on the agent's behalf.
   - **What `run` returns** is the output that arrived after the command, as plain text (ANSI escapes stripped), bounded by `MAX_TEXT_BYTES` (16 KB, the end kept), with `{tab, timed_out}`. It returns when output goes quiet for `idle_ms` (default 800 ms) or after `timeout_s` (default 60 s); the process usually keeps running, which the tool description says.
4. **Output is an event; input is an event.** Everything a tab prints goes on the bus as `terminal.output {tab, seq, data}`: at once, up to 8 sends per `output_batch_ms` window (default 50), so a keystroke's echo never waits; a flood past that goes out as one batch at the end of the window (amended 2026-11-22: it used to hold every first byte for the full 50 ms), split so one event's `data` is at most `max_event_bytes` (default 16 KB, never inside a UTF-8 character). `seq` is per tab, so a client can tell a gap from a repeat.
   - **`terminal.opened`, `terminal.resized`, `terminal.closed`** carry the tab's lifecycle, so a client that attaches mid-session knows what to draw and when to stop.
   - **Input is logged as `terminal.input {tab, source, bytes, text?}`.** `text` is kept only for the sources `agent` and `run`, never for `user`: a keystroke can be a password, and the log is written to disk.
5. **Config knobs, with the plugin's defaults.** A slot's `config` may set `shell` (default `$SHELL`, else `/bin/zsh`, else `/bin/sh`), `login` (default true: start it as a login shell), `max_tabs` (8; `open` past it fails), `output_batch_ms` (50), `max_event_bytes` (16 KB) and `scrollback` (the `pdh-vt` default). Nothing here is a protocol change: the knobs are the plugin's.
6. **No sandbox.** Shells run as the daemon's user, in the session's workspace, with the daemon's environment. Anything else would contradict the point of the feature (running `cargo build`, a dev server, `ssh`), and the person is the same user as the daemon. It is documented in the plugin's module docs and here rather than enforced.

## Consequences

- **Additive protocol change:** six new methods, one new plugin, `PROTOCOL_VERSION` stays 1. A daemon without the plugin answers `NotReady`; a client that does not know the methods never calls them.
- **The GUI and TUI still render shells themselves.** The daemon owns the PTY, not the pixels: a client draws the screen from `terminal.output` events (and from the log after `session.attach`). `pdh-client` gains `crates/pdh-client/src/terminal.rs`, one-liners over `Client::call`.
- **A tab's screen is a projection of the log.** `pdh_vt` replays the batches, so a client's rendering and the plugin's `read` can disagree only by bytes neither has seen; `seq` is what makes that visible.
- **Scrollback is in the daemon's memory**, bounded by `scrollback` per tab and `max_tabs` per session. Nothing is persisted: a restarted daemon has no shells, and the log's `terminal.output` events are history, not a live tab.
- **The tests are integration tests** (`crates/pdh-daemon/tests/terminal.rs`, `crates/pdh-terminal/src/tests.rs`): a client opens, types, runs and reads; `run` without a tab opens one; a reattached client rebuilds the tab from the log; and every method is routed, with a bad argument answered as an ordinary RPC error.

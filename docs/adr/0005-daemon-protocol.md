# 0005: Daemon protocol and TUI

Status: accepted (Phase 5, 2026-11-03)

## Context

Through Phase 4, `pdh run` built a session inside its own process. The session died with the process, and approvals could only be answered on stdin. Phase 5 makes the daemon the owner of sessions, with every UI a client of one protocol (docs/design.md, "Daemon protocol and UI"):

- the TUI;
- `pdh run`;
- later, the native and web clients.

No kernel changes were needed: `KernelBuilder::session` already let the daemon choose session ids.

## Decisions

1. **One daemon, many sessions.**
   - **Start and stop:** `pdh daemon` runs in the foreground. Clients start it detached, in its own process group and logging to `$PDH_HOME/daemon.log`, when no daemon answers. `pdh daemon stop` signals it.
   - **Sessions:** each session is still one `Session` (one kernel) in `$PDH_HOME/sessions/<id>/`. The daemon writes the session's *effective profile* there, as `profile.toml`, with absolute plugin paths. The session watches that file, plugin-manager changes are written to it, and a resume reads it.
   - **Lifetime:** sessions keep running with no client attached. Attaching to a stopped one resumes it from its log.
   - **Ids:** the daemon creates the id and passes it to the kernel, so a session's directory name and its events' `session` field are the same. Before this they differed.

2. **Transport and auth.**
   - **Transports:** JSON-RPC 2.0 over a Unix socket (one message per line) and a WebSocket on `127.0.0.1:<random>` (one message per text frame). Both feed one transport-agnostic connection handler.
   - **Runtime files:** `$PDH_HOME/run/` (mode 0700) holds `daemon.json` (mode 0600) with `{pid, socket, ws_url, token, protocol}`.
     - The token is 32 random bytes, new on every daemon start.
     - **Where the token lives:** the phase prompt said "the session dir"; one daemon serves many sessions, so it lives in the daemon's state dir.
   - **Handshake:** every connection's first request must be `initialize {protocol, token, client}`. A wrong token or a request before `initialize` gets `UNAUTHORIZED` and the connection is closed. A protocol major mismatch gets `VERSION_MISMATCH`, with both versions in `data`.
   - **Short socket path:** when `$PDH_HOME/run/daemon.sock` is too long for `sockaddr_un` (104 bytes on macOS), the socket moves to `/tmp/pdh-<uid>/<hash>.sock`. `daemon.json` holds the real path.

3. **Protocol v1** (`pdh-protocol`, typed serde, no tokio).
   - **Typing:** `Call` is an adjacently tagged enum (`method` + `params`), and the `Method` trait ties each params type to its name and result type for typed clients.
   - **Methods from the design doc:**
     - Sessions: `session.create`, `session.list`, `session.attach`.
     - Turns and approvals: `turn.submit`, `turn.cancel`, `approval.respond`.
     - Plugins: `plugin.list`, `plugin.load`, `plugin.unload`, `plugin.config.set`.
     - History: `log.read`.
     - Notifications: `event`, `view.update` (no producers until Phase 6).
   - **Additions:**
     - `session.detach`, `session.close`;
     - `session.fork {session_id, turn}`;
     - `session.search {query, limit}`;
     - the `lagged` notification;
     - `initialize`.
   - **Session env:** `session.create` (and `attach`/`fork`, for resuming) carries `env`: the client's values for exactly the env names the profile grants. The session uses them instead of the daemon's environment, which fixes "the daemon was started before I exported the key". They are registered with the redactor and never logged. Phase 9's keychain replaces this.
   - **Turn events:** `turn.submit` returns the turn number at once; progress is events. The daemon adds `session.turn.failed {turn, error}` and `session.turn.cancelled {turn}`. One turn runs at a time; a second submit gets `BUSY`.

4. **Attach and reconnect.**
   - **Ordering:** `session.attach {from_seq?}` subscribes to the bus first, flushes the log, then reads the backlog. The response (`{head, state, pending_approvals, resumed}`) is queued before any `event`. The backlog `from_seq..=head` follows, then live events, deduplicated by seq.
   - **Gaps and slow clients:**
     - A gap in the live stream (the forwarder lagged on the bus) is filled from the log file.
     - Each connection has a bounded queue of 8,192 messages. A client that falls further behind gets `lagged {last_seq}` and is disconnected, then reconnects with `from_seq`.
   - **Client state:** clients keep nothing that is not in the log. `pdh_client::Transcript` folds events and ignores seqs it has seen, so backlog plus live (with overlap) gives the same transcript as the whole log (proptest).
   - **Approvals:** answered over the protocol. A session tracks unanswered `tool.call.approval.requested` events from the bus. `approval.respond` emits `tool.call.approval.resolved` with the request as its cause, as the stdin path did.
     - A pending approval survives any number of client restarts.
     - It does not survive a daemon restart: the tool-registry that was waiting is gone, so a resumed session does not list it.

5. **Cancel.** `turn.cancel` aborts the turn's task, waits for it, then emits `session.turn.cancelled`. Three changes make dropping a turn mid-flight safe:
   - **WASM instances:** each world adapter holds its instance through a `CallSlot` guard. A call that does not complete (dropped, or failed part-way) discards the instance, and the next call instantiates a fresh one. Plugin state lives in the log, so nothing is lost.
   - **tool-registry:** a guard closes a dropped `dispatch` with `tool.call.finished {status: "cancelled"}`, caused by the call's latest event. `exec` already killed its child process on drop.
   - **session-store:** on `session.turn.cancelled`, the fold answers every tool call left without a result ("cancelled by the user", `is_error`). Without that, the next request would carry an orphan tool call, which providers reject.
   - **Process plugins** (model-claude-sdk): the late response is discarded. Interrupting `claude -p` itself is not done yet.

6. **Fork.** `session.fork` creates a new session whose log starts with `session.forked {of, turn, at_seq}`.
   - **Copied events:** it re-emits the original's conversation events (`session.*` except `started`/`replay`/`forked`, plus `tool.call.*`, `model.*` and `context.*`) up to the start of turn `turn+1`. Timestamps are preserved and causes remapped to the new seqs.
   - **Profile and workspace:** the fork copies the original's effective profile and workspace, then resumes as a normal session. The session-store fold and the TUI transcript work unchanged.

7. **Search.** `session.search` opens each session's `pdh-index` (updated incrementally) and merges FTS5 hits by rank.
   - **Snippets:** the FTS table is contentless, so snippets come from the event itself.
   - **Index schema 2:** the index records each event's byte offset (`Index::event(seq)` reads one event directly). An index with another schema version is rebuilt.

8. **Images.**
   - **Submission:** `turn.submit.images = [{media_type, data}]` (base64, up to 5 MB each). The loop puts them on `session.user`, and the Phase 4 offloader moves the bytes into the blob store.
   - **WIT:** `image-ref` is now `{media-type, data}`: plugins get the bytes inline, since a sandboxed plugin can't read the blob store.
   - **Providers:** model-anthropic sends base64 image blocks. model-openai-compat sends `image_url` data URLs. model-claude-sdk sends stream-json image blocks.

9. **`pdh run` is a thin client.** It connects, or starts the daemon, then:
   - creates the session (or attaches with `--resume <id>`);
   - submits the prompt and prints with the existing printer, now fed events one at a time;
   - answers approvals on stdin (`--yes` approves every request) and cancels on Ctrl-C.

   `--in-process`, or `--session <dir>`, keeps the Phase 3 path.

10. **TUI** (`clients/tui`, binary `pdh-tui`; `pdh tui` execs it).
    - **Stack:** ratatui 0.30 and crossterm.
    - **Design:** state (`App`) turns keys into `Action`s and applies events; rendering is a pure function of it. Both are tested with `TestBackend` on the Phase 3 fixture.
    - **Features:**
      - a session sidebar with live state;
      - a transcript with collapsible tool calls (policy, approval, input, rendered output);
      - an approval modal;
      - a plugin manager: reload, unload, load, and edit config as TOML in `$EDITOR`, with a live activity strip;
      - a log view with topic-glob filters and a per-call tree;
      - fork at a turn, and search across sessions;
      - image paste: a clipboard image with Ctrl-V, or a pasted image path.
    - **Notifications:** OSC 9 plus notify-rust when a session you aren't looking at waits on approval or finishes. `PDH_NOTIFY` turns them off.
    - **Connections:** the TUI attaches to every live session, so it can notify for any of them. It reconnects in the background and re-attaches from `Transcript::next_seq`.

11. **Shell output panes.**
    - **The `VtScreen` trait:** `feed` bytes, get styled `Line`s. The default is the vt100 crate (0.18).
    - **Ghostty:** libghostty-vt 0.2.2 builds here (it needs Zig) and sits behind the off-by-default `ghostty` cargo feature, so CI needs no Zig. Its bindings are marked unstable, so that backend renders plain rows.

## Consequences

- `pdh run` now leaves a daemon running. `pdh daemon stop` ends it.
- **New crates:** `pdh-protocol` (filled in), `pdh-client` and `clients/tui`. The workspace now includes `clients/*`.
- **Kernel:** unchanged (1,914 lines).
- **Not done yet:**
  - interrupting a `claude -p` turn on cancel;
  - `view.update` producers (Phase 6);
  - multi-line TUI composer niceties (no history, no completion);
  - colored output in the ghostty backend.

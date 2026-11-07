# 0013: Self-upgrade handoff

Status: accepted (Phase 10, 2026-11-07)

## Context

PDH should be able to run a build of PDH that PDH made, without losing the session that made it. Before Phase 10:
- a second daemon refused to start while one was listening;
- shutdown unlinked the socket and `daemon.json` unconditionally;
- an in-flight turn was aborted with nothing written to the log;
- sessions came back only when a client attached;
- `pdh run` gave up when the daemon went away.

Every session's state is already in its hash-chained log, and Phase 5 clients reattach from their last seq. So "keep the session" can mean: close it cleanly here, resume it from the log there.

## Decisions

1. **What is upgraded: the daemon binary only.** Plugins keep coming from the paths in each session's profile (`plugins-dist`, or Creator's `$PDH_HOME/plugins`), so the new daemon serves the same plugin artifacts. Plugin changes go through Creator (ADR 0009) or a rebuilt `plugins-dist`; `self.eval` gates a branch's binary and its freshly built plugins together.

2. **Preconditions** (`daemon.upgrade {binary, gate, commit}`), checked before anything is touched:
   - the gate passed (`passed: true`) for exactly this binary (`binary_hash` = blake3 of the file);
   - `<binary> version --json` reports the same protocol version. The handshake requires an exact match, so a protocol change would lock every connected client out; such builds are refused, and need a restart of daemon and clients together.

   Through the protocol, the gate report comes from the caller, and the trust boundary is the daemon's token (the local user). The `self.upgrade` tool uses only gate passes it recorded itself, in memory, as Creator does with trials.

3. **Quiesce, don't interrupt.** The old daemon refuses new turns, sessions, forks and attaches (`BUSY "upgrading"`), then waits until every live session is idle with no pending approval (default 10 min, else the upgrade fails and the daemon keeps serving). A turn that called `self.upgrade` finishes first: the tool only schedules the handoff. So no turn is ever cut off, and the log never holds a half-finished turn.

4. **Handoff, in order:**
   1. Log `daemon.handoff.started {from, to}` in every live session.
   2. Close every live session (dispose plugins, flush the log), remembering `(id, client env)`.
   3. Spawn `<binary> daemon --takeover`. The sessions and their env go over its stdin, so secrets the client supplied never touch disk.
   4. The successor:
      - binds `run/daemon.sock.next`;
      - resumes each session from its log (`session.started {resumed:true}`) and logs `daemon.handoff.finished {from, to}`;
      - `rename()`s `daemon.sock.next` over `daemon.sock`. On Unix the rename is atomic: a new connection reaches exactly one daemon, never neither.
      - writes `daemon.json` (new pid, token, WebSocket port) and prints `ready <pid>`.
   5. The old daemon replies `{pid, sessions}`, stops, and exits. Its connections close; clients reconnect through `daemon.json` and reattach from their last seq (the TUI and GUI already did this; `pdh run` now does too).

5. **Failure keeps the old daemon.** If the successor fails to spawn, exits, says `failed: …`, or isn't ready within 120 s, the old daemon:
   - kills it and removes `daemon.sock.next`;
   - resumes every session itself;
   - logs `daemon.upgrade.failed {reason}`;
   - clears the upgrading flag.

   The socket never moved, so clients never noticed beyond a short `BUSY`.

6. **Files belong to whoever `daemon.json` names.** On shutdown, a daemon removes the socket and `daemon.json` only if `daemon.json` still holds its own pid. That way the old daemon's exit can't delete the successor's files.

7. **`daemon.info`** reports pid, version, protocol, `binary_hash`, binary path, start time and `upgraded_from`, so the agent, the skill and the user can confirm which build is serving. `pdh daemon info` and `pdh version --json` expose the same facts.

## Consequences
- The session that asked for the upgrade survives it: its turn ends, it is resumed from the same log by the new daemon, and its history (model view included) is rebuilt by folding the log, as on any resume.
- Subagent children that are loaded but idle are resumed as ordinary sessions; their parent link isn't restored (it only matters while `agent.run` is waiting, and a waiting turn blocks the handoff).
- A handoff costs one plugin mount per live session, typically seconds.
- In-process sessions (`pdh run --in-process`) aren't part of any daemon and aren't upgraded.
- Rollback after a *successful* handoff is another upgrade, to the old binary. The gate requires a passing report for that binary too, which the old build has.

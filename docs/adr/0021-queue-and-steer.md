# 0021: Queue and steer messages while a turn runs

Status: accepted (2026-11-22).

## Context
While a turn ran, the daemon answered every `turn.submit` with BUSY, and the clients refused Enter ("Stop it first"). There was no way to correct the agent mid-turn ("use b.rs, not a.rs") or to line up the next request without waiting for the turn to end.

## Decisions
1. **`turn.submit` gains `when: steer | queue`.**
   - **Absent:** BUSY while a turn runs, as before.
   - **Not running:** every value submits a new turn.
   - **Response:** `Submitted` gains `queued` (the queue id) and `steered`.
   - **`turn.unqueue {session_id, id, send}`:** takes a queued message back. With `send`, it goes in now: as a steer if a turn runs, else as a new turn.
   - `session.mode_submit` and `session.configure` still answer BUSY (ADR 0019).
2. **Every change is an event the daemon logs:**
   - `session.steer {turn, text, images?}`;
   - `session.queued {id, text, images?}`;
   - `session.unqueued {id, reason: removed | steered | sent}`, logged before the turn it starts.

   The queue lives in memory in `Running`. A resumed session rebuilds it from these events, and nothing restored starts on its own.
3. **The session store places a steer at the next safe point:**
   - after a reply with no tool calls;
   - once every tool call of the step has a result;
   - at the end of a turn.

   Never between a call and its result, and never right before a reply (which some APIs would read as a prefill). It becomes a user message headed "[The user sent this while you were working]". `view` reports `head` and `last_steer`.
4. **The loop answers late steers.** After a reply with no tool calls it looks again. If a steer landed after its request, it runs another step instead of finishing. The turn reports `seen`, the newest seq its last look covered, in `session.turn.finished` and its result.
5. **End of a turn** (under the turn lock, so a steer sent at the same moment is never dropped):
   - **Unread steers run next:** those logged after `seen` become the next turn, joined. Its input carries `steer_seqs`, so the store drops their earlier copies and the model sees them once.
   - **Otherwise the next queued message runs.**
   - **After a failed or cancelled turn,** nothing starts on its own. A held steer stays in the history as a user message.
6. **Clients:**
   - **Client fold:** a steer is `Item::Steer` inside the running turn (no new turn), and `Transcript.queued` lists the waiting messages.
   - **GUI keys:** Enter steers and Cmd-Enter queues. A bar above the composer gives the hint and lists queued messages with Steer now / Send and ✕.
   - **TUI keys:** Enter steers and Ctrl-L queues; `/queue`, `/send n` and `/unqueue n`, and `[n queued]` in the status bar.
   - **Command results** (`{submit}`) queue while a turn runs.

## Consequences
- **No kernel or WIT change.** The protocol change is additive (`PROTOCOL_VERSION` stays 1).
- **Model adapters** already accept a user message after tool results: Anthropic and Bedrock merge same-role turns, and claude-sdk sends it as a new user message.
- **A steer costs at most one more step:** a steer the model has answered once is not resent.
- **Not done:** editing a queued message in place, or reordering the queue.

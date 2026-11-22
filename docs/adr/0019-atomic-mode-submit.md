# 0019: Set the mode and submit as one step

Status: accepted (2026-11-21). Amends 0018, decision 6 (ordering).

## Context
In plan mode, "Approve & run (auto)" and `/mode auto` did nothing. The plan plugin answered `[{action: mode auto}, {submit: plan}]` and logged `plan.approved`, but no `session.settings.changed` or `session.user` followed.

- **The cause was a stale GUI.** It was built before the `mode` action and list results existed, while the daemon was rebuilt after them. It dropped the list without a word and showed `unknown command action "mode"` only in the one-line status bar. **New build · Restart** didn't appear because no newer `pdh-gui` existed: only `pdh` had been rebuilt.
- **There was a latent bug as well.** A client carried out the approve result as two independent calls, `session.configure` and then `turn.submit`. When the configure failed, the plan was still sent, and the agent was told to implement while it was still read-only.

## Decisions
1. **`session.mode_submit {session_id, mode, text}`** sets the mode the way `session.configure` does. Only if that worked does it start `text` as a turn, on the same path as `turn.submit`. It answers `{settings, turn}`: the new settings (as `session.configure` answers them) and the turn number.
   - **On failure nothing is sent.** If the mode change fails (for example an unknown mode), its error is returned and there is no `session.user`.
   - **Order in the log:** `session.settings.changed` comes before the turn's `session.user`.
2. **BUSY while a turn runs.** `session.mode_submit` answers `code::BUSY` with "a turn is running: stop it, then approve again". `session.configure` (and so `session.agent`) now answers `code::BUSY` too, instead of a generic failure. Clients can then tell the person to press Stop.
3. **Unknown methods answer `METHOD_NOT_FOUND`.** Older daemons answered them with `INVALID_PARAMS` and serde's "unknown variant `…`". `RpcError::is_unknown_method` recognises both.
4. **The GUI pairs results.** In a result list, a `{action: {kind: mode, mode}}` directly followed by `{submit}` becomes one `session.mode_submit`. This is what the plan plugin's Approve and `commands-core`'s `/plan task` return. Other items still run in order.
   - **The text stays in the composer** until the daemon has taken it, so a failure loses nothing.
   - **Fallback for older daemons:** on an unknown method, the GUI calls `session.configure`, then `turn.submit`, and submits only after the configure succeeded.
   - **The mode chip updates from the reply** to `session.configure` and `session.mode_submit`, without waiting for the event.
5. **Failures are visible.** The GUI shows these as a note (the banner a `{note}` result uses), not only in the status line:
   - failed `session.configure`, `session.mode_submit`, `ui.command`, `turn.submit` and `command.run` calls;
   - an action kind it doesn't know;
   - a button answer it can't carry out (anything but a command result, `null`, `{}` or `[]`).

   Each note says what to do. The ones about something the GUI doesn't understand suggest rebuilding `pdh-gui`.
6. **The GUI warns when it is older than its daemon.** If the daemon's executable was modified more than 60 s after the GUI's own, and there is no newer GUI to restart into, a note says so. It tells the person to rebuild `pdh-gui` and restart.

## Consequences
- **Additive protocol change:** one new method, and `PROTOCOL_VERSION` stays 1. The `BUSY` and `METHOD_NOT_FOUND` codes replace `FAILED` and `INVALID_PARAMS` only in the cases above.
- **The TUI still runs the pair as two steps.** It awaits the configure first, as before, but it still submits when the configure fails. Moving it to `session.mode_submit` is left for later.
- **The two steps aren't one lock.** If another client starts a turn between the mode change and the submit, the submit answers `BUSY` and the mode stays changed.

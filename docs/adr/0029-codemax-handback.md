# 0029: Codemax handback: the planner takes over a stuck implementer, and reviews the result

Status: accepted (2026-11-25; proposed 2026-11-24). Builds on ADR 0025 (codemax), 0021 (steering), 0026 (the reviewer's verdict). The decisions below describe it as built; "As built" lists what changed from the proposal.

## Context
- **Codemax is one-way today.** A codemax session plans on the plan model, and approving the plan moves it to the implement model for good (ADR 0025). Nothing watches how the implementer does.
- **A stuck implementer burns the turn.** The loop only counts steps. When the implementer repeats a failing edit, reverts and re-applies it, or reruns the same failing test, it carries on until `max_steps` and the turn fails without an answer. A smaller implement model (a local one, say) hits this far more often than Opus.
- **Nobody checks the work against the plan.** The plan the user approved is never compared with what the implementer did. The factory's reviewer (ADR 0026) does this only for task merges.
- **Other harnesses do the handback.** A planner model plans and reviews; an executor implements; when the executor gets stuck or loops, control goes back to the planner to recover and finish. PDH has the parts (per-request routing, steering, the reviewer's verdict format) but not the loop.

## Decisions
1. **A `codemax-guard` plugin** (WASM, world `service-plugin`, services `codemax-guard@1` and `tool@1`, slot `codemax_guard`) watches a codemax session. `settings::codemax` mounts it when the session has a loop and the plan and implement models differ, with the two models in its config and its data folder in the daemon's home; the mode layer passes it the session's mode. It keeps its state in what it folds from the log, so a resumed session refolds the same state:
   - **it pulls, at step boundaries:** the loop calls `check {step, max_steps}` before each model request (an optional service), and `end` after the turn. Each call folds what the log gained since the last one (`read-log`, the `log` capability). Live events (`[events] subscribe`) would arrive after the loop had already sent its next request, so a handback could land a step late; the pull makes it land before the request it changes;
   - escalations the fold fires while a tool runs (`asked`, from the request of `codemax.escalate` itself) wait for the next `check`;
   - every `codemax.escalated` carries `at`, the seq of the event that fired it, so a refold never logs one twice, and one from a turn that has ended is not acted on late;
   - a turn that ended without `end` (a cancel) is settled by the next `check`.
2. **Friction signals.** While the implement model drives a turn, the guard counts, per turn:
   | Signal | Fires when | Default |
   | --- | --- | --- |
   | `repeat` | the same tool with the same input returns the same result N times, with no successful edit in between (a rerun after an edit is not a loop) | 3 |
   | `churn` | an edit puts back text an earlier edit in this turn removed (a revert), or one file is edited N times with no passing check between | revert, or 6 |
   | `same_failure` | a check fails N times with the same output (diagnostics results, or a shell command's exit code and its last lines, normalized) | 3 |
   | `error_streak` | N tool calls in a row end in an error | 5 |
   | `budget` | the implementer has used this share of the turn's `max_steps` | 0.7 |
   | `asked` | the implementer calls `codemax.escalate {why}` (a tool it has in implement mode) | on |

   Each signal can be turned off. The first one to fire hands back. Only calls the implement model made count (the model `model.routed` names when the call is requested). A check is a `cargo.*` diagnostics call, or a `shell.exec` whose command starts with one of `check_commands` (`cargo `, `just `, `make`, `npm test`, …); a passing check resets the per-file edit counts. Failures compare after normalizing (digit runs, whitespace), so the same failure at another line or with another timing is the same. After a signal fires, the counters start over.
3. **Handback, mid-turn.** When a signal fires, the guard:
   1. logs `codemax.escalated {turn, signal, evidence, step}`;
   2. emits `model.selected {provider, model, by: "codemax"}` for the plan model, so the router sends the next request to the planner. The router keeps it in its own slot, tried before a `/model` pick, so clearing it (`{provider: null, cleared: true, by: "codemax"}`) brings the user's pick back instead of dropping it;
   3. logs `codemax.handoff {turn, to, model, brief}`, which the session store folds into the view as a user-role message marked `handoff`. Unlike a steer (ADR 0021) it waits only for open tool calls: logged between steps it is in the very next request; logged by `codemax.delegate` it follows that call's result. It is never dropped by a later turn.

   The **brief** is built by code from the log, not by a model:
   - the approved plan (`plan.approved`), or the user's request when `plan_first` is off;
   - what fired, with its evidence (the repeated call, the failing output's last lines);
   - the files edited this turn and the steps used.

   It ends with the planner's choices: finish the work itself, or hand a narrower instruction back down.
4. **Any provider on either side.** The plan and implement models are whatever Settings → Models names: `claude-plan` (`claude -p` on the user's plan), OpenRouter, Command Code, Bedrock, the Anthropic API, or a local server (`local`). A handback can switch between any two of them inside one turn. That holds because:
   - **the view is the session's, not the provider's:** every request carries the whole view from the session store, in PDH's neutral message format, and each provider plugin translates it. Nothing relies on state a provider keeps between requests (a `claude -p` conversation, a prompt cache, a server-side thread);
   - **tool calls carry over:** call ids and results stay in the neutral format, so a model can answer tool results that another model's calls produced. Provider-only parts (thinking blocks, signatures) are dropped from what another provider sees;
   - **the window is the target's:** `check` answers `{model}`, the model the next request goes to after a handback, and the loop passes it to `maybe_compact {model}`, so the compactor checks the view against the *target* model's context window (from the catalog). A local implement model's window can be much smaller than the planner's, or the other way round;
   - **errors fall back as usual:** if the target model is down or rate-limited, the router's fallback list applies (ADR 0011), and `codemax.escalated` records which model actually took over.

   Phase 2's tests switch between the scripted model and the OpenAI-compatible plugin against a local fake server, both directions (the planner answers tool calls the other made, in its own wire format).
5. **Handing back down.** The planner has `codemax.delegate {instructions}` (offered only while it has the turn; `codemax.escalate` only while the implementer drives; neither in plan mode, and the policy allows both without asking). It logs `codemax.delegated`, clears the override (`model.selected {provider: null, cleared: true, by: "codemax"}`), and logs a `codemax.handoff` with the planner's instructions, so the implement model resumes with them.
   - **Cap:** `max_handbacks` per turn (default 2). After that, the guard stops watching and the planner finishes the turn. `codemax.delegate` then answers that the cap is reached.
   - **At the end of the turn** the override is cleared, so the next turn starts on the mode's model as usual.
6. **Review.** When a turn the implement model drove finishes having changed files, the guard queues a review turn on the **review model** (decision 7; the plan model unless set):
   - **queuing:** at `end` the guard logs `codemax.queued {key, kind: "review", round, of, text}` and sends `text` to its own session through `sessions@1` (`send`, `when: "queue"`, `notify: false`), which queues it after the running turn. `settings::codemax` adds the `sessions` slot when it mounts the guard. The fold knows a queued turn by its exact text, so it tells review and fix turns from the user's own;
   - **the review turn** runs with a `model.selected {by: "codemax", purpose: "review"}` override, set by the first `check`, and cleared at its end. It offers no codemax tools, isn't watched for friction and leaves no `codemax.turn`. Its prompt names the approved plan (or the user's request), the files changed and the verdict format, and asks the reviewer not to change files but to read them and the diff;
   - **the verdict** is the reviewer's JSON block (`{"verdict": "approve" | "changes" | "block", "findings": [...]}`, ADR 0026), parsed with the factory's code, now in the `pdh-review` crate that the daemon and the guard share. The guard logs `codemax.reviewed {turn, of, round, verdict, findings}`;
   - **approve:** the work is done;
   - **changes:** a fix turn (`kind: "fix"`) for the implement model lists the findings; when it finishes with changes, the next round's review follows;
   - **block, no verdict, or changes in the last round:** nothing more is queued; the review's answer, with its findings, is the last thing the user sees;
   - at most `review_rounds` rounds (default 2) per user request.

   The review is a turn the user sees and can stop, not a hidden side call.

   **Addendum (2026-12-06): reviews are top-level only.** A review turn
   queues itself through `sessions@1`, which runs after the running turn.
   That is right for a top-level session, where the turn keeps going and
   the review is the next thing the user sees; it is wrong for an
   `agent.run` child, which returns its final answer when its turn ends. A
   review queued afterwards would change the branch after the parent
   already has the result, and the parent's own codemax review (and the
   factory's merge review, when the change lands) still cover it. So
   `settings::compose` turns `review` off for child sessions (and mounts no
   `sessions` slot for the guard, since the review is the only turn the
   guard queues), while handback stays on: a handback is a mid-turn routing
   change inside the child's own turn, not a turn of its own.
7. **Everything codemax does is a setting.** Settings → Models → Codemax holds it all, in `settings.toml` under `[codemax]` (ADR 0025's table, extended):
   - **Models**, each any ticked `provider/model` (decision 4):
     - `plan`: plans, and takes over on a handback (default `claude-plan/claude-opus-5-5`);
     - `implement`: the executor (default `claude-plan/claude-sonnet-5-5`);
     - `review_model`: reviews implemented turns (decision 6). Empty means the plan model. (Named apart from the `review` stage below; both live in `[codemax]`.)
   - **Stages**, each on or off:
     - `plan_first` (default on): a codemax session starts in plan mode, and the work waits for an approved plan. Off: it starts in the session's mode on the implement model, and the brief and review use the user's request instead of a plan;
     - `switch_on_approval` (default on): approving the plan moves the session to the implement model. Off: the plan model also implements, and handback has nothing to hand back from;
     - `handback` (default on): decisions 2 to 5;
     - `review` (default on): decision 6.
   - **Limits:** `max_handbacks` (default 2), `review_rounds` (default 2).
   - **Friction rules** (`[codemax.friction]`): `sensitivity`, `low`, `medium` (default) or `high`, a preset for the thresholds in decision 2; under **Advanced**, each signal's threshold, or off. A threshold set by hand overrides the preset.
   - **`on_by_default`** stays (ADR 0025): whether new sessions start with codemax on.

   Idle sessions pick up a change at once and busy ones after their turn, like `default_mode` (ADR 0027 decision 11): the page's save rebuilds every loaded codemax session's profile (`refresh_codemax`).

   How the stages compose (`settings::codemax`): `switch_on_approval` off routes every mode to the plan model, so the guard watches the plan model and hands nothing back; the guard is mounted when a handback is possible (on, and the plan and working models differ) or the review is on, and not at all when neither. `handback` off reaches the guard as `handback: false`: no signal fires and the implementer has no `codemax.escalate`, while reviews still run.
8. **What the user sees:**
   - the header's codemax chip names the stage and the model driving: "Codemax · planning on Opus", "implementing on Inkling 2 Mini", "Opus took over", "reviewing on Opus". The transcript fold (`pdh-client`) keeps who drives (`Driver`) from `model.selected {by: "codemax"}`; the TUI's status line shows the same stage;
   - the transcript shows a divider at each handback, delegation and review verdict, with the signal and its evidence (`Item::Codemax`, drawn by the GUI and the TUI);
   - the Trajectory tab has a CODEMAX row for each (the planner's brief in the handback row's detail; a blocking verdict in the error tone) and a mark on the model lane of its timeline.

9. **Handback metrics.** Every handback is kept as data, to compare implement models and tune the friction rules later:
   - **per session:** at the end of a turn the implement model drove, the guard logs `codemax.turn {turn, implement, plan, handbacks: [{signal, step, evidence}], delegated, finished_by: "implementer" | "planner", review: {rounds, verdict} | null, steps, implement_steps, status, date}` (`date` is the turn end's UTC day). `finished_by` says who ended the turn: the implementer (no handback, or the planner handed back down), or the planner;
   - **reviews:** each verdict is its own ledger line (`{kind: "review", session, turn, of, round, implement, verdict, findings, date}`), so `codemax.turn.review` stays null and the implemented turn's line is written when it ends;
   - **across sessions:** the same record is appended to a ledger in the guard's folder (`/data/handbacks.jsonl`, by default `$PDH_HOME/data/pdh.codemax-guard`), one line per turn, with the session id and date, like `budget-ledger`. The guard keeps nothing else there, and a turn's line is written once (keyed by session and turn, so a refold doesn't add it twice);
   - **reading it:** `codemax-guard@1.stats {since?, implement?}` sums the ledger per implement model: turns, turns with a handback (the rate), handbacks per signal, turns the planner finished, review verdicts. Settings → Models → Codemax shows that table (the page's `codemax_stats`), and `pdh codemax stats [--since <date>] [--implement <model>] [--json]` prints it, reading the ledger without a daemon. The sum and the table live in the `pdh-codemax` crate, shared by the guard and the daemon;
   - the records hold signal names, counts and short evidence (the tool name, the check, the last lines of a failure), never file contents or prompts. Evidence passes the log's secret redaction like any event.

## As built: what changed from the proposal
- **Pull, not subscribe.** Phase 1 watched with `[events] subscribe`. Live events reached the guard after the loop had sent its next request, so a handback landed a step late; the loop now calls `check` before each request and `end` after the turn, and the guard folds the log with `read-log` there (decision 1). Escalations fired while a tool runs wait for the next `check`.
- **The handoff waits only for open tool calls.** Folding `codemax.handoff` like a steer held it while the turn was busy, so it missed the planner's first request; the session store places it once no tool call is open (decision 3).
- **A rerun after a successful edit isn't a repeat.** The first `repeat` counted reruns of a check after a fix; a successful edit clears the repeat counts (decision 2).
- **The review queues itself through `sessions@1`.** The proposal said "a review turn"; it is queued to the session's own queue (`send`, `when: "queue"`, `notify: false`), so it shows and can be stopped, and `settings::codemax` adds the `sessions` slot (decision 6). The eval runner, with no daemon, gives its sessions a `sessions@1` that queues for itself.
- **Two small shared crates.** `pdh-review` (the verdict parser, moved out of the daemon's `project.rs`) and `pdh-codemax` (the ledger sum and table) are plain crates the daemon and the WASM guard both depend on by path.
- **Settings names.** The review model is `review_model` in `[codemax]`, apart from the `review` stage switch. `switch_on_approval` off leaves the guard watching the plan model with nothing to hand back, but still reviewing; `handback` off reaches the guard as `handback: false` (decision 7).
- **Tests keep the real home clean.** The guard's ledger folder comes from the daemon's home (and the eval run's folder), never a fixed `~/.pdh` path.

## Consequences
- **No kernel or WIT change.** Plugins change a little: the loop calls an optional `codemax-guard@1` (`check`, `end`); the router keeps a codemax override apart from the `/model` pick; the compactor takes the target `model`; the session store folds `codemax.handoff`; `settings::codemax` mounts the guard.
- **Cost moves to the stronger model only when needed.** Handbacks run on the plan model and reviews on the review model; the limits and the stage switches bound them.
- **False positives are the main risk.** A legitimate run of edits to one file, or a test fixed in several tries, can look like churn. Hence the conservative defaults, per-signal switches, and evals for the healthy case (below).
- **Open questions:**
  - **Steps after a handback.** If `budget` fires at 70% of `max_steps`, the planner has only the rest (the guard reads `max_steps` from the loop's `check`). Should the loop grant extra steps on `codemax.escalated` (a `loop-react` config, `handback_steps`)?
  - **The reviewer can still edit.** The review turn runs under the session's policy; its prompt asks it not to change files. A read-only review would need a per-turn policy layer.
  - **Signals outside codemax.** The same guard could escalate any session to a stronger model. Left for later.

## Implementation plan
Each phase ends with its tests passing, and lands as its own commit.

1. **Guard core (signals only).** Done. `plugins/codemax-guard`:
   - folds tool, edit and model events per turn; computes the six signals; logs `codemax.escalated`, but takes no action yet;
   - unit tests per signal (pure functions over event lists), including the healthy cases that must not fire;
   - a host test (`crates/pdh-wasm-host/tests/codemax_guard.rs`): the loaded component logs a repeated failing edit once, and a remounted guard refolds the log without logging it again.
2. **Handback.** Done. The guard emits the override and `codemax.handoff`; the brief builder; `codemax.escalate` and `codemax.delegate` tools; the cap; clearing at turn end; the compaction check against the target model's window (decision 4). The loop's `check`/`end` calls and the router's codemax slot (decision 3).
   - `plugins/session-store`: fold `codemax.handoff` into the view.
   - `settings::compose`: mount the guard for codemax sessions, with its config.
   - Daemon tests (`crates/pdh-daemon/tests/codemax.rs`) with the scripted model: the implementer repeats a failing read, the planner takes over and finishes; the planner delegates back and the implementer finishes; the model log shows each switch, the override clears at the end, and the ledger has the turn.
   - Metrics (decision 9): `codemax.turn` at turn end, the ledger line (written once), `stats`; tests that a refold adds no second line and that `stats` sums per model and signal.
   - Cross-provider tests (decision 4): scripted ↔ OpenAI-compatible against a local fake server, both directions; a tool call made by one answered by the other; a switch to a smaller window compacts first.
3. **Review.** Done. The queued review turn (`sessions@1` to itself), the verdict parsing (the `pdh-review` crate, shared with `project.rs`), findings to the implementer as a fix turn, rounds, block → the user; each verdict in `codemax.reviewed` and the ledger (decision 9).
   - Daemon tests: approve; changes, then approve; block.
4. **Settings and UI.** Done. The extended `[codemax]` table in `user_settings.rs` (review model, the four stage switches, limits, `[codemax.friction]`), read by `settings::compose` (`plan_first` replaces codemax always entering plan mode; `switch_on_approval` decides `mode_models`); the Settings page's Codemax card (three model pickers, stage switches, limits, sensitivity, advanced thresholds); the header chip, transcript dividers, Trajectory rows (GUI and TUI); the handback stats table on the Codemax card and `pdh codemax stats` (decision 9). ADR 0025 gets a note that 0029 extends its table.
5. **Evals.** Done. Mock-model tasks in `evals/`: a looping implementer that the planner rescues (`codemax-rescue-calc`); a healthy run with no handback (`codemax-healthy-calc`, whose planner script breaks the code, so a false handback fails it); a review that sends work back (`codemax-review-calc`). Goldens recorded and the baseline updated in their own commit.
   - The eval runner reads `[task.codemax]`: the plan model's script (`plan_mock`) and Settings → Codemax values. A mock run puts the router over two scripted providers; a live run takes Settings → Codemax's models. The guard's ledger stays in the run's folder.
   - In-process there is no daemon queue, so the runner gives the session a `sessions@1` that only queues turns for itself, and runs them after the task's turn (at most 8).
   - Scores keep `handbacks` (the `codemax.escalated` count), so the baseline records when the guard fires; the gate doesn't threshold it yet.
6. **Docs.** Done. This ADR to accepted, with "As built"; a codemax handback line in CLAUDE.md; the plugin-authoring skill's service-plugin section on pulling at step boundaries instead of subscribing, with the guard as the example (its code is too large for a template).

## Addendum: hand-off prompts

An implementer that re-explores the codebase spends its step budget before it implements, and the guard hands back at 85% of `max_steps`. So when approval switches to a different model, `settings::codemax` sets the plan entry's `handoff` to the implement model, and the plan plugin uses it twice. Its plan-mode section tells the planner that a smaller model implements the plan without its exploration, so the plan must be self-contained: files and line ranges, current and new code, helpers to reuse, tests, verify commands, repo rules, and a subagent's task text when the work is delegated. The approval message tells the implementer that the plan has the context it needs: read only what it edits, don't re-explore, and start a delegated subagent at once. Without `handoff` (codemax off, or `switch_on_approval = false`) both texts are unchanged.

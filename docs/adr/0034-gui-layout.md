# 0034: GUI layout: header, side panel, session area, prompt area, footer, and motion

Status: accepted (2026-11-27). See **As built** at the end. Builds on ADR 0006 (view tree), 0017 (view regions), 0018 (session settings), 0022/0027 (Tasks, Pipelines), 0024 (Settings), 0025/0030 (codemax, code mode), 0033 (scroll regions). Amended by ADR 0037 (Tasks is a sidebar page; session todos).

## Context
- The native client (`clients/gui`) grew one feature at a time. Its 40px header now holds the sidebar toggle, the agent, model, mode, codemax, code-mode and patches chips, plugin `status` views, a new-build button, the daemon light, the status text, ⚙ Settings, + New, the Tasks · Pipelines button, the terminal toggle and the panels toggle.
- Side content is in three separate panes, each with its own toggle and width: `right` views (`panels_view`), `global` views (Tasks and Pipelines, `global_panel`) and the terminal (`terminal_view`, a fixed 520px).
- The centre column's tabs are Chat and then each `main` view in whatever order its events arrived. In the coding profile that is Chat, Plan, Trajectory. The Plan tab shows even when there's no plan, with a "No plan yet" note.
- Nothing animates. Panels and popovers appear and vanish in one frame.
- There is no cross-session spend view. `model.cost` events carry `dollars` and `usage` in every session's log. `tokenstats.rs` sums them for `pdh log stats --tokens`. The router and `budget-ledger` keep running totals for budgets only (one ledger, self-improvement).
- Patches are now chosen by agents (`patches = [...]` in an agent file). Picking them per session in the header or the New session dialog is a second, conflicting way to do it.

## Decisions

### 1. Six areas
The window becomes six areas, top to bottom and left to right:

| Area | Holds |
| --- | --- |
| **Header** (always shown, 40px) | Left: ☰ sidebar toggle, the **spend chip** ("$1.23 Today"), **+ New**. Right: plugin `status` views, "New build · Restart" when one is ready, and launchers for the side panel (Tasks · Pipelines, `>_` Terminal, `◧` panel toggle). |
| **Sidebar** (left) | Main, Sessions, Agents, as before. |
| **Session area** (centre) | The current session: tabs **Chat, Trajectory, Plan** (other `main` views after Trajectory, Plan always last), then `bottom` views, approval bar, queue, note and popover. |
| **Prompt area** (bottom of the session area) | The composer. Under it, a row of controls: agent, mode (ask/auto/plan, ⇧⇥), codemax and code mode on the left; the model picker, and Send or Stop, on the right. |
| **Side panel** (right) | One panel whose tabs are, in order: Tasks and Pipelines (the `global` views), Terminal, then each `right` view (cost panel and the like). |
| **Footer** (always shown, 28px) | ⚙ Settings on the left; the status text, right-aligned and growing leftwards, in the middle; the daemon light on the right. |

### 2. Where each existing piece goes

| Piece | Before | After |
| --- | --- | --- |
| Agent, model, mode, codemax and code-mode chips | header | prompt-area control row (same ids: `agent-chip`, `model-chip`, `mode-chip`, `codemax-chip`, `code-mode-chip`). Their pickers open upward, above the composer. |
| Patches chip and picker | header | **removed** |
| New session dialog's patch toggles | dialog | **removed**. `Cmd::Create.patches` stays, always empty from the GUI. Settings → Plugins keeps its home-wide patch switches (the `factory` patch). Those aren't a per-session choice, and the daemon still reads them. |
| + New | header right | header left |
| Status text | header right | footer, clickable: opens the status drawer |
| Daemon light and its popover | header right | footer right; the popover opens upward |
| ⚙ Settings (Cmd-,) | header | footer left. The page still replaces the session area's content. |
| Tasks · Pipelines | own pane, own toggle and width | side-panel tabs. The header button opens the panel on the Tasks tab, or closes it if that tab is showing. |
| Terminal (Cmd-J) | own pane, fixed 520px | side-panel tab. Cmd-J and `>_` open the panel on the Terminal tab (and focus it), or close it if that tab is showing. Its grid follows the panel's width. |
| `right` views (Cmd-Alt-B) | own pane | side-panel tabs. `◧` and Cmd-Alt-B show or hide the panel on its last tab. |
| `status` views | header | header (unchanged) |
| `bottom` views | under the transcript | unchanged |

The side panel keeps one width (`panels_width`, dragged at its left edge, 240–720px, as the old `right` pane did). The chosen tab is persisted as `side_tab` in gui.json. `terminal_open` and `global_width` stop being read. The panel shows when `panels_open` is true and it has at least one tab.

### 3. Plan appears only with a plan
The Plan tab (`pdh.plan`'s `main` view) shows when its tree has a plan, which is when it has buttons (Approve, Edit, Send back). The "No plan yet" and "Plan mode is on" placeholders have no buttons, so the tab is hidden then. If the Plan tab was chosen and it disappears, the session area falls back to Chat. No plugin change is needed.

### 4. Spend: `spend.summary`
- **Source.** `model.cost` events in every log under `$PDH_HOME/sessions/*/session.jsonl`. These are the events `pdh log stats --tokens --all` reads, and the ones the router writes once per priced call. Subagent logs are sessions too. A parent's `subagent.finished` is not counted, so nothing is counted twice. Calls on a plan (`claude-plan`) log `dollars: 0` and add tokens but no dollars.
- **Index.** `pdh_daemon::spend::SpendIndex` keeps, for each log, the byte offset read so far and the totals per local date: dollars, tokens (input + output) and calls. Each call reads only what the logs gained since the last one, line by line. A line is parsed only if it contains `"topic":"model.cost"`, and an incomplete last line waits for the next call. A log that got shorter (it was replaced) is read again from the start. The first call reads everything, off the async runtime (`spawn_blocking`). The index lives in `Sessions` behind a mutex.
- **Method.** `spend.summary {}` → `SpendSummary`:
  ```text
  { today: Bucket, days: [Bucket; 5], weeks: [Bucket; 4], months: [Bucket; 4],
    avg_day, avg_week, avg_month: f64, since: Option<date> }
  Bucket { start: "YYYY-MM-DD", label: String, dollars: f64, tokens: u64, calls: u64,
           models: [{ model, provider, dollars, tokens, calls }] }
  ```
  Days, weeks and months are local time. A week starts on Monday and a month on the 1st. Each list is oldest first and ends with the current period. The averages are total dollars divided by the number of days from the first recorded spend to today (at most 90 days back), times 1, 7 and 365.25/12. `since` is that first day.
- **Client.** The bridge asks on connect, every 30 s, and when the chip is clicked (`Cmd::Spend` → `Update::Spend`). A daemon without the method answers "method not found"; the chip then reads "$— Today" and the popup says the daemon is too old. `PROTOCOL_VERSION` doesn't change, because adding a method is compatible.
- **Popup.** Clicking the chip shows the average per day, week and month; a Daily / Weekly / Monthly switch (5 days, 4 weeks, 4 months); one bar chart of dollars for the chosen range, with each bar labelled and its value on hover; and the tokens for the period. It is drawn with plain divs, with no chart library.
- **By model (amendment 2026-11-30).** The index also keeps each day's totals per model (keyed by the model id, or the provider when a call names none), and every `Bucket` carries `models` (`#[serde(default, skip_serializing_if = "Vec::is_empty")]`): the period's dollars, tokens and calls per model, most dollars first, then tokens. Unpriced calls add $0 to their model but still count as calls. Under the chart the popup shows "Models · <period>" for the current period (today, this week, this month) or a bar picked in the chart (click a bar to pick it, click it again or switch the range to go back): one stacked bar (`spend-models-bar`, segments `spend-model-seg-<i>`) of each model's share of the dollars (of the tokens when the period cost $0), and one row per model (`spend-model-<i>`: colour dot, model, share, dollars; tooltip provider · tokens · calls), or "No model calls in this period.". Colours come by rank from `theme::series` (accent, green, purple, yellow, blue, red, then dim). The popup scrolls past 620 px.

### 5. Status history and drawer
`Root` keeps the last 8 distinct status texts with their times (`status_log`). Each `receive` and each render records `status` if it changed. Clicking the footer's status text slides a drawer up from the footer, newest first, scrollable. It closes on a second click, on Esc, or when clicking outside it.

### 6. Motion in GPUI
GPUI 0.2.2 has `with_animation` (an `Animation` with a duration and easing, including `ease_in_out`), but it runs only when an element first appears. It can't animate something leaving, and it can't reverse midway. So:
- **`motion::Motion`** is a small state machine per animated thing: `{ open, since: Instant, duration }`. `sync(target, now)` starts a transition when `target` changes, and starts from the current position if a transition was still running, so a reversal midway is smooth. `progress(now)` returns 0..1 through `ease_in_out`; `visible(now)` stays true while closing. `Root::render` calls `window.request_animation_frame()` while any `Motion` is moving, and does nothing when all are at rest. Durations: panels and drawers 220 ms; popups and modals 160 ms.
- **Panels and drawers slide, ease-in-out.** The sidebar and the side panel slide in from their edge, and the status drawer slides up from the footer. While moving, a panel is drawn as an overlay (absolute, offset by `(1 − p) × width`) and takes no layout space. When the transition ends it joins the row layout. This keeps the chat, an expensive cached layout, from being laid out on every frame: once when a panel starts to close, and once when it finishes opening.
- **Popups and modals: Apple-style.** These are the spend popup, the daemon popover, the agent and model pickers, the New session dialog and the status drawer's card. They fade in from transparent (`opacity`) and scale up slightly, from 96% to 100%. GPUI can't scale a div's contents, so the scale is drawn by the card's size and offset: width from 0.96w to w, kept centred on its anchor, plus a 6px rise. Closing is the reverse at the same speed.
- **Tests.** `Root.motion` is off in the test harness, where durations are zero and every transition finishes at once, so tests see the final layout in one paint. `Motion` has its own unit tests with explicit `Instant`s: the easing curve, reversal midway, and `visible` while closing. A macOS "reduce motion" switch is left for later.

## Phases
1. **Spend API.** `spend.summary` in pdh-protocol; `spend.rs` (index and summary) with unit tests (local days, Monday weeks, months, incremental read, partial lines, a shortened log, averages); the handler in `server/conn.rs`. *Done when:* the daemon tests pass and `spend.summary` answers from a test home.
2. **Header and footer.** New header (☰, spend chip, + New on the left; status views, new build and launchers on the right) and footer (⚙, status text, daemon light); the status log and drawer; the patches chip, its picker and the dialog's patch section removed. *Done when:* GUI tests find + New left of the session area, the chip left of + New, ⚙ and the light in the footer, the drawer listing the last 8 statuses newest first, and no `patches-chip`.
3. **Prompt area.** Agent, mode, codemax, code-mode and model controls under the composer, with pickers opening upward. *Done when:* the existing chip tests click them in their new places, and a test checks they sit inside the composer's bounds.
4. **Side panel and session tabs.** One panel with Tasks, Pipelines, Terminal and `right` tabs; launchers; the terminal sized from the panel; tabs ordered Chat, Trajectory, Plan, with Plan only when there is a plan. *Done when:* the terminal, tasks and views tests pass against the panel, and a test shows Plan hidden without a plan, shown with one, and last.
5. **Motion and spend popup.** `Motion`, panel and drawer slides, popup and modal appearance, the spend popup with averages and the D/W/M chart. *Done when:* the `Motion` unit tests pass, a GUI test opens the popup and switches the chart range (5, 4, then 4 bars), and the workspace checks pass.

## As built
All five phases are done. The daemon part landed as its own commit; the GUI phases landed together, because they share `layout.rs` and the new `Root::render`. Where the build differs from the decisions above:
- **Terminal tab.** `terminal_open` is kept, and means "the side panel has a Terminal tab". Cmd-J and `>_` add the tab and show it, or remove it if it is showing. Without this, a panel with no other tabs would open a shell by itself.
- **The side panel starts closed** (`panels_open` defaults to false), like Claude Desktop's. Opening it (◧, the Tasks button, Cmd-J) is remembered. `global_width` is gone. `bottom` views no longer hide with the panel.
- **The ◧ button shows whenever there is a session**, so the header doesn't shift when a view arrives.
- **Pickers** are drawn inside the prompt area, anchored above it (`bottom: 100%`): the agent picker at its left, the model picker at its right.
- **The prompt area hides while the Settings page is open.** The page isn't a session, and the taller prompt area covered its last rows.
- **Closing.** The New session dialog and the pickers fade in but close at once, because their state is gone when they close. The spend popup, the daemon popover, the drawer and both panels animate both ways.
- **`/patch` without a name** shows a note instead of the removed picker. `/patch <name>` still switches one for the session.
- **`patches.rs`** (the GUI's patch discovery) is removed. Settings → Plugins keeps its home-wide patch switches.
- **Tests.** GPUI 0.2.2 never clears `debug_bounds`, so a test can't see an element disappear. After closing something, the tests check the state (`drawer_open`, `Motion::visible`) instead. The chart's bars have per-range ids (`spend-bar-weekly-3`), so a range switch shows up as new bounds. Tests: `the_header_starts_with_spend_and_new_and_the_footer_has_settings_status_and_light`, `the_status_drawer_lists_the_last_eight_statuses_newest_first`, `the_spend_chip_opens_averages_and_a_chart_by_day_week_and_month`, `the_session_controls_sit_in_the_prompt_area_and_pick_upward`, `tabs_are_chat_trajectory_plan_and_plan_needs_a_plan`, `one_side_panel_holds_tasks_the_terminal_and_right_views`, `a_sliding_panel_overlays_the_session_until_it_lands`, `the_dialog_offers_no_patches_and_creates_without_them`; `motion::tests`; and, for the daemon, `spend::tests` and `server::spend_summary_sums_model_cost_across_sessions`.

## Amendment (2026-11-28): spend at API rates
- **What the figures mean.** Every dollar figure is the API-rate equivalent of the calls, Claude on your plan included (ADR 0011 amendment). It is not what you were billed. The popup's subtitle says "at API rates".
- **Re-pricing old events.** `SpendIndex` prices a `model.cost` again from the catalog (shipped plus `$PDH_HOME/catalog/catalog.json`, loaded on the first refresh) when it has usage but `dollars: null`, or when it is `claude-plan` at `$0` (logged before plan usage was priced). The index lives in memory, so after an upgrade the past days fill in.
- **Unpriced calls.** A call that still has no price adds $0 and counts in `Bucket.unpriced` (`#[serde(default)]`, so older answers still parse). The popup then shows "n unpriced": under that bar (`spend-unpriced-<range>-<i>`), in the bar's tooltip, and in a line for today (`spend-unpriced-today`). The chip itself still reads `Today $X`.

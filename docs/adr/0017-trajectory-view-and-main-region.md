# 0017: Trajectory view, three view nodes and the `main` region

Status: accepted (2026-11-20)

## Context

Developer harnesses such as DeepSeek Harness show a session's *trajectory*:
- a timeline of where the time went (waiting on input, the model, tools);
- one row per step, tagged SYSTEM / USER / CONTEXT / ASSISTANT / TOOL / SUBAGENT / ERROR, with turn markers.

PDH's log has all of this. The chat transcript hides most of it, and the side panels (ADR 0014) are too narrow for it. PDH's rule still holds: behavior lives in plugins and clients only draw. So the view must be a UI plugin, and the clients need a few more generic nodes and a full-size place to draw them. The kernel is unchanged.

## Decisions

1. **Three view nodes** in `pdh_protocol::view::Node`. They are additive, parsed leniently like the others (missing fields take defaults, numbers may be strings or floats), and `PROTOCOL_VERSION` stays 1. An older client shows them as `Unsupported` placeholders.
   - `timeline {lanes: [{label, spans: [{start_ms, end_ms, tone, label}]}], total_ms}`: horizontal lanes. Spans are placed in proportion to `total_ms`.
   - `entry {tag, tone, text, detail, indent, marker, meta}`: one row with:
     - a colored badge `tag`;
     - one line of `text`, truncated;
     - `detail`, shown when the row is expanded (expansion is client-local state);
     - `indent` (0..=3);
     - a gutter `marker` (e.g. "Turn 2");
     - right-aligned `meta` (e.g. "2.6s").
   - `toolbar {items: [{label, command, args, on}]}`: toggle chips. Each one runs a plugin command like a button, and `on` highlights it. `view_model::actions` lists the chips in draw order, so keyboard selection in the TUI and clicks in the GUI mean the same thing.

   `tone` is a free string. Clients map `user`, `context`, `model`, `tool`, `subagent` and `error` to colors, and dim any other value.
2. **A `main` region** (`[ui.views.<id>] region = "main"`): a full-size alternative to the chat transcript.
   - **GUI:** a tab bar sits at the top of the session's centre column. "Chat" comes first, then each `main` view by its title.
     - Choosing a view replaces the transcript. The composer, approvals and bottom panels stay, so the user can keep chatting.
     - The choice is kept per window, in memory. It falls back to Chat when the view goes away.
     - cmd-1 shows Chat and cmd-2 shows the first `main` view.
     - The bar is hidden when there are no `main` views.
   - **TUI:** `main` views appear in the Panels tab with every other view.
   - **Older clients:** an unknown region goes on the right, as before.
3. **`plugins/trajectory`** (WASM `ui-plugin`, id `pdh.ui.trajectory`, view `trajectory`, region `main`, no capabilities) folds these topics:
   - `session.*`, `context.injected` and `model.request`/`model.response`;
   - `tool.call.{approval.requested,approval.resolved,started,finished}` and `subagent.{started,finished}`;
   - `budget.exceeded`.

   It does not read `tool.call.output`, which is too chatty. The fold is plain Rust, unit-tested on the host, and it builds:
   - **Rows:**
     - one SYSTEM row per turn summarising its prompt sections;
     - CONTEXT rows for other injections, such as skills (tool results are already TOOL rows);
     - USER and ASSISTANT rows (with model latency and tokens);
     - TOOL rows under the step, showing input → short output, the duration and the approval;
     - SUBAGENT rows;
     - ERROR rows for failed or cancelled turns and exceeded budgets.
   - **Lanes:**
     - Input: from the user message to the turn's first model request;
     - Model: from request to response;
     - Tools: from start to finish, with subagents in their own tone.
   - **Commands:**
     - `filter {show: all|turns|calls|subcalls}`;
     - `collapse_context {on?}`, which hides SYSTEM and CONTEXT rows.
   - **Bounds:**
     - it keeps at most 2,000 rows and 2,000 spans;
     - one render has at most 400 rows and 600 spans, because every render is logged as `ui.view.updated`;
     - text is capped at 200 characters and details at 4,000.

   The plugin is in the `coding` profile and in `profiles/patches/trajectory.toml`, not in `mock`.

## Consequences

- **Goldens:** `fixtures/views/trajectory.json` is the fold's own output (a plugin test checks this). The TUI test and the GPUI test render it:
  - the GPUI test clicks the Trajectory tab, runs a chip, expands a row and returns to Chat;
  - a daemon test runs a mock turn and checks the published tree.
- **Reuse:** the new nodes are generic. Any plugin can draw a timeline or a log-like list, and any view can take the `main` region.
- **Not done:**
  - GUI tooltips on timeline spans;
  - zoom and scroll on the time axis;
  - persisting the chosen tab in `gui.json`;
  - keeping a row expanded when its text changes (expansion is keyed by tag and text);
  - showing a subagent's own steps inline (they live in the child session's log).

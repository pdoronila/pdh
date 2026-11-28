# 0033: View-tree scroll regions: a fixed header and a body that follows the latest rows

Status: accepted (2026-11-28; proposed 2026-11-27). Builds on ADR 0006/0017 (declarative view tree, `main` region views). See **As built** at the end.

## Context
- The Trajectory tab (`plugins/trajectory`, `Fold::render` in `src/fold.rs`) returns one flat panel: toolbar, summary line, timeline, then one `entry` per step. The GUI's `main_view` (`clients/gui/src/panels.rs`) puts the whole tree in one `overflow_y_scroll` div with no scroll handle, so the toolbar, summary and timeline scroll away, and new steps appear below the fold.
- The view tree (`crates/pdh-protocol/src/view.rs`, `Node`) has no scroll container, no "follow the end" property and no fixed-header idea.
- The chat transcript already does what is wanted: `ScrollHandle` plus a `follow` flag; scrolling up stops following; a "Jump to latest" overlay and reaching the bottom start it again; `at_bottom` (`clients/gui/src/window.rs`) checks within 24px; per-session state is persisted (`persist.rs`).

## Decisions
1. **A new node: `scroll`.** `{type: "scroll", id, follow: "end" | "none", children}`. A region that scrolls on its own; `follow: "end"` keeps it at the bottom as children are added, until the user scrolls up. `id` keys the scroll state, so redraws keep the position.
2. **The GUI renders a view with a `scroll` child as a column.** Nodes before the `scroll` stay fixed at the top; the `scroll` node takes the remaining height with its own `ScrollHandle` and the chat's follow logic (scroll up stops following, a "↓ Latest" overlay and reaching the bottom resume it). Scroll state is per session and view and is persisted like the chat's. A view without a `scroll` node renders as today.
3. **The TUI and other renderers** draw a `scroll` node's children inline (as today's flat list), so older clients and plugins are unaffected; an unknown node already falls back to `Unsupported`.
4. **Trajectory uses it.** Toolbar, summary and timeline stay outside; the step entries go into `scroll {id: "steps", follow: "end"}`. The "N earlier rows not shown" note goes at the top inside the scroll region.
5. Other views (tasks, cost panel) may adopt it later; not part of this ADR.

## Phases
1. **Node, GUI and TUI.** `Node::Scroll` in pdh-protocol with serde tests; GUI rendering with fixed header, own handle, follow and "↓ Latest", persisted state; TUI inline fallback. *Done when:* protocol round-trip tests, GUI tests (gpui test harness) that new rows keep the view at the bottom while following, that scrolling up stops following, and that "↓ Latest" resumes it.
   **Done.** `Node::Scroll {id, follow: end|none, children}` (`Follow`, lenient parse: an unknown `follow` is `none`; `walk` enters it, so its buttons are actions). GUI: `main_view` splits a panel at its first `scroll` child (`scroll_split`): the title and the nodes before it are a fixed header, the region is its own `overflow_y_scroll` with a `ScrollHandle` in `Root::view_scroll` (keyed `session/plugin/view#id`), and nodes after it are a fixed footer. While following, each render scrolls to the bottom; a wheel scroll up stops it and shows "↓ Latest"; Latest or reaching the bottom resumes it. The gui-handoff keeps each region's offset and follow flag (`Handoff.views`) across a restart into a new build. A `scroll` node anywhere else renders its children inline, and a view without one renders as before. TUI: inline. Tested by `view::tests::scroll_regions_round_trip_and_parse_leniently`, the GUI tests `a_scroll_region_follows_new_rows_until_scrolled_up` and `a_handoff_restores_drafts_scroll_and_the_dialog`, the persist round trip, and the TUI test `a_scroll_region_draws_inline`.
2. **Trajectory.** `Fold::render` puts entries in the scroll region. *Done when:* the trajectory fold tests check the structure, and the plugin-authoring skill documents the node (`cargo pdh gen-skill`). Status accepted with an "As built" note.
   **Done.** `Fold::render` returns the toolbar, the summary line and the timeline, then `scroll {id: "steps", follow: "end"}` holding the "N earlier rows not shown" note (when there is one), "No activity yet." or the step rows. `fixtures/views/trajectory.json` has the new shape. Tested by the fold tests (`rows_scroll_under_a_fixed_header` checks the structure; the others read rows from the region), the golden tree, the GUI trajectory test (the `steps` region sits below the fixed header) and the TUI trajectory test (rows inline). The plugin-authoring skill lists the node.

## As built
Both phases are done, as the decisions say. Notes:
- The split happens only in a `main` view's top-level panel, at its first `scroll` child. Nodes after the region stay fixed below it. A `scroll` node anywhere else draws its children inline.
- Following is per region and per session (`Root::view_scroll`, keyed `session/plugin/view#id`). While following, each render scrolls the region to the bottom. A wheel scroll up stops it; "↓ Latest" or reaching the bottom resumes it.
- "Persisted like the chat's" means the gui-handoff (`Handoff.views`), which a restart into a new build carries over. gui.json doesn't keep the positions.

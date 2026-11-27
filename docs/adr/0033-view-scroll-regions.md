# 0033: View-tree scroll regions: a fixed header and a body that follows the latest rows

Status: proposed (2026-11-27). Builds on ADR 0006/0017 (declarative view tree, `main` region views).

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
2. **Trajectory.** `Fold::render` puts entries in the scroll region. *Done when:* the trajectory fold tests check the structure, and the plugin-authoring skill documents the node (`cargo pdh gen-skill`). Status accepted with an "As built" note.

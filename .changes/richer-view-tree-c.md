---
workspace: minor
---
View trees (ADR 0042, phase C): content nodes `code` (highlighted by a small built-in highlighter; a line opens its file there), `diff` with `path` and per-hunk actions, `chart` (bar, stacked bar, line, sparkline) and `icon` (also an attribute on buttons, entries, stats, panel titles and tabs), drawn by the GUI, the TUI and the text render; the preview linter checks them.
The spend chart is now a view: the global host's `pdh.spend` (region `settings`) draws averages, a bar chart per range stacked by model and the current period's models table; the GUI's header chip pops it up (and Settings lists it as Spend), replacing the native chart.
View patches: a big view (4 KB and up) re-rendered by a WASM UI plugin is logged as `ui.view.patched {plugin, view, base, ops}` against the last one (ops by node `id`: replace, append, remove, and set/splice inside a node's JSON), whole again every 50 patches or when the patch isn't at most half the tree; clients apply them on their base and ask for a missed one whole with `ui.resync`; the compact attach backfill folds patches into one tree. Over 500 trajectory steps the logged bytes drop to about 3% of whole trees.

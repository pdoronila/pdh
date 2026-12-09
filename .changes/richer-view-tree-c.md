---
workspace: minor
---
View trees (ADR 0042, phase C): content nodes `code` (highlighted by a small built-in highlighter; a line opens its file there), `diff` with `path` and per-hunk actions, `chart` (bar, stacked bar, line, sparkline) and `icon` (also an attribute on buttons, entries, stats, panel titles and tabs), drawn by the GUI, the TUI and the text render; the preview linter checks them.
The spend chart is now a view: the global host's `pdh.spend` (region `settings`) draws averages, a bar chart per range stacked by model and the current period's models table; the GUI's header chip pops it up (and Settings lists it as Spend), replacing the native chart.

---
workspace: minor
---
View trees (ADR 0042, phase B): layout nodes `row`, `columns`, `details` and `tabs`; tables with keyed action rows, node cells and client-side sorting; `paging {total, more}` on tables, lists and scrolls; per-entry `actions`. The GUI, TUI and text render draw them; open sections, chosen tabs and sorts are client state that survives a GUI upgrade. Region `settings`: Settings → Skills is now a view of the daemon's global host (`pdh.settings.skills`), drawn as a section of the GUI's Settings page and, in the TUI, by `/settings` (it opens the global host's Panels tab; ←/→ pick a form field, Space switches a toggle). The Tasks page's todo cards fold their context into a `details`, and the native views open sessions with `open {kind: session}`.

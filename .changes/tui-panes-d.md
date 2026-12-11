---
workspace: minor
---
TUI panes, phase D (ADR 0044): `pdh tui --rex --install-lua` writes `pdh.lua` beside Rex's `init.lua` (load it with `require("pdh")`): a resume trust rule (by `pdh-tui`'s path) so Rex brings PDH's panes back after a server restart, and palette actions PDH: Switch Session…, PDH: Open View… and PDH: Open Panes (also `rex do pdh_switch_session session=<id>` and friends).

---
workspace: minor
---
TUI panes, phase B (ADR 0044): `pdh tui --pane sidebar` and `--pane chat`, and `--group <g>`: panes in one group follow one session, chosen in the sidebar or chat pane or with `pdh ui group select <g> <session>` (`pdh ui group show`, `pdh views --group`). The daemon keeps client groups in memory (`ui.group.join`/`select`/`get`, notice `ui.group.selected`). In a layout the chat pane reports its session's status (OSC 7501) and the sidebar the other busy sessions.

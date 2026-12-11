---
workspace: minor
---
TUI panes, phase A (ADR 0044): `pdh tui --pane view <id> [--global]` draws one view full-screen (a session's, or the global host's: Tasks, Pipelines, Automations, Settings sections), `--pane log` the event log, `--session` picks the session, `--home` replaces `PDH_HOME`. The TUI reports what its sessions are doing to the terminal with OSC 7501 (Rex shows it on tabs and in its session picker; `--no-status` turns it off). New `pdh sessions [--all] [--json]` and `pdh views [<session>] [--global] [--json]` list sessions and views for scripts.

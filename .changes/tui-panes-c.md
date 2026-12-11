---
workspace: minor
---
TUI panes, phase C (ADR 0044): `pdh tui --rex [--workspace <dir>]` builds PDH's panes in Rex (sidebar, chat, trajectory, pipelines and a shell in the workspace) in a new tab of the Rex session it runs in, or a new Rex session. Panes take `--group rex` (their Rex session), set the terminal title, report how to restart them (OSC 7577, for Rex's session restore), and in Rex a view's `open` makes a split (files in `$EDITOR`, links with `rex open`); the chat pane comes forward when an approval arrives (`--no-steal-focus`).

---
workspace: minor
---
Bring a closed PDH pane back in Rex (ADR 0044): `/pane sidebar|chat|log|shell|<view id> [global]` in the TUI's composer, and Rex's palette action PDH: Open Pane… (`pdh_open_pane`, replacing PDH: Open View…), which lists the sidebar, chat, log and shell above the views. An open pane is focused, not doubled; the sidebar opens to the left, the chat to the right, the rest below; a shell opens in the session's workspace. Run `pdh tui --rex --install-lua` again to update pdh.lua.

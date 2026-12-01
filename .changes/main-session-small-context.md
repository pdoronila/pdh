---
workspace: minor
---
Keeping the main session's context small: new main sessions start with codemax off (Settings' default is for the user's own sessions); `task.list {all: true}` lists other sessions' open tasks only, newest first, at most 30 compact rows (own titles cut at 120 chars); `sessions.read` cuts long turns unless `full: true`; `sessions.list` leaves out empty fields and the absolute workspace when it has a name, skips subagents unless `subagents: true`, and lists the newest 40 with a final note; `profiles/main.toml` trims old tool results to stubs at 40k tokens and after 2 turns.

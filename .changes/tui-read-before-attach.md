---
workspace: minor
---
TUI: a session is read (log.read, compact) before it attaches, so it draws before its resume ends; messages sent while it opens wait and go out once it is attached; the session you look at attaches before the others.

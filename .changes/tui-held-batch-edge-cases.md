---
workspace: patch
---
TUI: a held message whose submit failed on a lost connection may have reached the daemon, so it is never sent again: it goes back to the composer (current session) or is named as possibly delivered (other sessions); the messages after it, never sent, stay held in order (ahead of ones typed later), a message the daemon refused stays held, and messages re-held by a late result after a reconnect go out at once when their session is already attached.

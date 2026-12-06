---
workspace: patch
---
TUI: a held message whose submit failed on a lost connection may have reached the daemon, so it is never sent again: it goes back to the composer (current session) or is named as possibly delivered (other sessions); the messages after it, never sent, stay held in order, and a message the daemon refused stays held; after a reconnect, held messages for a session already attached go out at once, and a session that was backing off is still reported as "backing off".

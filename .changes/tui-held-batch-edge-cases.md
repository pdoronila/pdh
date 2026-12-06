---
workspace: patch
---
TUI: a held message whose submit failed may have reached the daemon, so it is never sent again: after a failed or reconnect-orphaned batch it goes back to the composer (current session) or is named as possibly delivered (other sessions), instead of being held and resent; after a reconnect, held messages for a session already attached go out at once, and a session that was backing off before the reconnect is still reported as "backing off".

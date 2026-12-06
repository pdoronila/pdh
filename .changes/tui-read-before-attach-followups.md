---
workspace: patch
---
TUI: messages held while a session opens are sent in order by one task, and messages typed while that batch runs wait behind it; a batch that fails partway keeps the unsent messages held and says how many; after a reconnect, held messages that will not go out are returned to the composer (current session) or named in the status; a session whose attach fails backs off (5 s doubling to 60 s) instead of reopening every tick, and a reconnect clears that backoff.

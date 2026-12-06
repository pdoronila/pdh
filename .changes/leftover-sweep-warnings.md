---
workspace: patch
---
Leftover sweep warnings print the backend's error text instead of `Some("…")`, and a failed probe or recording task is reported as such rather than as an unreadable log.

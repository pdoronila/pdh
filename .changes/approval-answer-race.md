---
workspace: patch
---
Answering an approval the moment it appears no longer fails with "no approval pending": the daemon waits briefly for its own record of the request, which a quick client could get ahead of.

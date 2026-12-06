---
workspace: patch
---
In-process `pdh run` sessions are labelled with the owner tag of their home (their folder names the session id), so they are swept after a crash; the leftover sweep no longer holds the log lock across a container destroy (the lock is probed on a blocking thread first, then released, and retaken best effort to record the event).

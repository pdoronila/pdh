---
workspace: patch
---
Searching sessions no longer hangs the first time on a home with many of them. It answers at once from what is indexed, reads the older sessions in the background on one core (and says how many are left), and adds what it finds. Pressing Enter again no longer starts the work a second time. Indexing a session is about seven times quicker. The GUI sidebar's Tasks button fits again beside the search button.

---
workspace: patch
---
The daemon works where its data is: started in a folder without `profiles/` (a Rex pane in `~`), it moves to the nearest folder above its executable that has one, else `$PDH_HOME`, so it finds the default profile, patches, agents, pipelines and plugins (the Settings page no longer lists no plugins or patches).

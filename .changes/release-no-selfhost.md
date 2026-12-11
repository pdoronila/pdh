---
workspace: minor
---
Release builds ship without self-hosting: a `no-selfhost` build of `pdh` has no self-improve agent, no selfhost patch or `self.*` tools and no `pdh upgrade`, and the release tarballs leave the agent, patch and skill out (ADR 0043).

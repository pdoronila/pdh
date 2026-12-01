---
workspace: minor
---
self.check ignores changesets (`.changes/`): they no longer force a whole-workspace test run, and a commit that only adds changesets runs no tests.

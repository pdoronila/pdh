---
workspace: minor
---
Factory: a repo's `.pdh/project.toml` takes `[checks] eval` (run after lint) and `[[deploy]]` steps that run in the main checkout in the background after a task merge or `self.merge` touched their `paths` (events `project.deploy.started`/`.finished`, the task's note); PDH's own file rebuilds the plugins, and only announces the daemon upgrade (the daemon step has no `run`; the running daemon is not replaced).

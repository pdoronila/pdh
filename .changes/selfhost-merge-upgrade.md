---
workspace: patch
---
`self.upgrade` works after `self.merge` (the task list may already have removed the worktree: the merged commit is used); a task's branch that can't be deleted no longer fails its cleanup.

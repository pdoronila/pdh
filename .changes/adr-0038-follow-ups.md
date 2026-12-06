---
workspace: patch
---
Global host follow-ups: a pipeline run from the Pipelines form that fails to start deletes the empty "Pipeline: <name>" session it made (new plugin-only `sessions@1` `delete`, for unused sessions only), and a failed `session.global` lookup shows on the Tasks page with Retry instead of "Loading tasks…" forever.

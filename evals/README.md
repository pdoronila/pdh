# Eval suite

PDH's regression suite for self-made changes (Phase 10; docs/adr/0012-eval-gate.md).

- `tasks/<name>.toml`: a task on a fixture repo. `[task]` sets `fixture` (relative to the repo root), `prompt`, `check` (a command run in the workspace afterwards; exit 0 = pass), `kind`, `mock` (the model-mock script for the deterministic suite) and `max_steps`.
- `fixtures/`: fixture repos used only by evals.
- `golden/<name>/`: recorded sessions, replayed against their recorded tool results; they must stay identical.
- `baseline.json`: the deterministic suite's scores.
- `gate.toml`: the thresholds.

```bash
pdh eval run                      # the mock suite, gated against baseline.json
pdh eval run --dist <plugins-dist> # a candidate plugin build
pdh eval run --agent worker       # real models (baseline in $PDH_HOME/evals)
pdh eval run --record-golden && pdh eval run --update-baseline   # after an intended change
```

Change tasks, goldens, the baseline or the thresholds in their own commit, reviewed by a human. Never change them in the same change they are judging.

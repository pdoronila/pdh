# Eval suite

PDH's regression suite for self-made changes (Phase 10; docs/adr/0012-eval-gate.md).

- `tasks/<name>.toml`: a task on a fixture repo. `[task]` sets:
  - `fixture`: the repo, relative to the repo root;
  - `overlay` (optional): files copied over the fixture, such as a seeded bug;
  - `prompt` and `kind`;
  - `check`: a command run in the workspace afterwards (exit 0 = pass); `{evals}` in it is this directory;
  - `mock`: the model-mock script for the deterministic suite;
  - `mock_profile`: the profile the mock run uses (default `mock`; `mock-coding` has the edit, search, cargo and git tools); live runs always use `coding`;
  - `max_steps`.
- `fixtures/`: fixture repos used only by evals. `mini-pdh` is a three-crate Rust workspace shaped like PDH (log, kernel, tools); `mini-pdh-bugs/` holds its overlays.
- `checks/`: acceptance scripts and held-out tests. `checks/mini-pdh.sh <task>` copies `checks/mini-pdh/<task>/` into the workspace (over anything the agent changed) and runs `cargo test --workspace`. The agent never sees these tests.
- `golden/<name>/`: recorded sessions, replayed against their recorded tool results; they must stay identical.
- `baseline.json`: the deterministic suite's scores.
- `gate.toml`: the thresholds.

```bash
pdh eval run                      # the mock suite, gated against baseline.json
pdh eval run --dist <plugins-dist> # a candidate plugin build
pdh eval run --agent default      # real models on the coding profile (baseline in $PDH_HOME/evals)
pdh eval run --agent default --task '*-mini-*'   # just the Rust-workspace tasks
pdh eval run --agent default --task '*-mini-*' --keep   # keep the sessions and workspaces to inspect
pdh eval run --record-golden && pdh eval run --update-baseline   # after an intended change
```

Change tasks, goldens, the baseline or the thresholds in their own commit, reviewed by a human. Never change them in the same change they are judging.

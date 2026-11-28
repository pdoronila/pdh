# Eval suite

PDH's regression suite for self-made changes (Phase 10; docs/adr/0012-eval-gate.md).

- `tasks/<name>.toml`: a task on a fixture repo. `[task]` sets:
  - `fixture`: the repo, relative to the repo root;
  - `overlay` (optional): files copied over the fixture, such as a seeded bug;
  - `prompt` and `kind`;
  - `check`: a command run in the workspace afterwards (exit 0 = pass); `{evals}` in it is this directory;
  - `mock`: the model-mock script for the deterministic suite;
  - `mock_profile`: the profile the mock run uses (default `mock`; `mock-coding` has the edit, search, cargo and git tools); live runs always use `coding`;
  - `max_steps`;
  - `golden = false` (optional): `--record-golden` records none for it (the token fixtures);
  - `follow_ups` (optional): more user turns after `prompt`, run in order in the same session (a multi-turn task; the mock script's responses continue across them);
  - `[task.codemax]` (optional, ADR 0029): run the task as a codemax session past planning. `plan_mock` is the plan (and review) model's script; the mock suite puts the router over two scripted providers, `impl` (the task's `mock`) and `lead` (`plan_mock`). The other keys are Settings → Codemax values (`handback`, `review`, `review_rounds`, `[task.codemax.friction]`, ...); live runs take the models from your Settings → Codemax. Turns the guard queues (reviews, fixes) run after the task's turn, as the daemon's queue runs them, and the guard's ledger stays in the run's folder. Each task's `handbacks` is kept in the scores.
  - `[task.code_mode]` (optional, ADR 0030): run the task with code mode on (the `profiles/patches/code-mode.toml` patch, `code.run` allowed). `compare = true` with `mock_off` (a script doing the same work with direct tools) runs it twice, as `<name>-on` and `<name>-off`, and the table's `code mode on/off` section compares their turns, steps, tokens and time. `--task <name>` selects both halves; goldens name a half.
- The `codemax-*` tasks: `codemax-rescue-calc` (the implementer loops, the planner takes over and fixes it), `codemax-healthy-calc` (a healthy run is never handed back; the planner's script would break the code, so a false handback fails the check) and `codemax-review-calc` (the review asks for changes, the fix turn makes them, round 2 approves).
- The `codemode-*` task: `codemode-feature-calc` does feature-calc's work. On, one `code.run` reads `calc.sh` and `test.sh` with `Promise.all`, then `fs.write`, then one `code.run` runs the tests; off does the same with direct calls. Its `-on` golden is the nested-call golden: replay answers each `code.run` from its recording, so the replay is checked against the golden's top-level calls, and the golden's nested calls must sit under their `code.run` (parent and cause).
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

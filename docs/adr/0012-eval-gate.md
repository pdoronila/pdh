# 0012: Eval suite and gate thresholds

Status: accepted (Phase 10, 2026-11-07)

## Context

Phase 10 lets PDH change PDH: Creator promotes (Phase 7) and PDH repo branches built by PDH. Tests say whether code is correct. They don't say whether the agent got worse: more steps, a bigger prompt, a task it used to finish and now doesn't, a tool sequence that changed. Phase 4 replay can show such differences, but nothing scored them or acted on them.

## Decisions

### The suite
1. **The suite lives in the repo**, under `evals/`, versioned with the code it judges:
   - `tasks/<name>.toml`: fixture, prompt, check command, kind, mock script, max steps;
   - `fixtures/`, for repos used only by evals;
   - `golden/<name>/`, recorded sessions;
   - `baseline.json` and `gate.toml`.
2. **A task passes when its `check` command exits 0** in the workspace after the session. The agent's own claim of success doesn't count.
3. **The default suite is deterministic.** Every task runs on the `mock` profile with its model-mock script, so the model's side is fixed and any change in steps, tokens or outcome comes from PDH itself (prompt sections, loop, registry, tools, kernel). It runs in about 10 s, so it can gate every change. `pdh eval run --agent <name>` runs the same tasks on real models; its baseline lives in `$PDH_HOME/evals/` because it depends on the user's models.
4. **Golden sessions** are recorded task runs, replayed with Phase 4 replay against their recorded tool results. A replay that is no longer identical, or that hits a call with no recorded result (`diverged`), means PDH now asks for different tools or arguments.
5. **Metrics come from the log alone:**
   - turns (`session.user`);
   - steps (`session.turn.finished`);
   - tokens (`model.response` usage);
   - dollars (`model.cost`);
   - wall time, which is reported but never gated.

### The gate
`eval::gate(candidate, baseline, thresholds)` is a pure function. Its result is logged as `eval.gate {subject, passed, regressions, warnings, pass_rate}`.

| Rule | mock | creator | live |
| --- | --- | --- | --- |
| A task that passed now fails | block | block | block |
| Pass rate drops | block | block | block |
| A task (or golden) disappeared | block | block | block |
| Golden replay not identical | block | block | warn |
| Steps per task grow | > 0% | > 0% | > 25% |
| Tokens per task grow | > 10% | > 50% | > 25% and > 2k |
| Total cost grows | — | — | > 15% |
| Repeats (medians compared) | 1 | 1 | 3 |

Why these numbers:
- **Mock is deterministic,** so behaviour has no noise to allow for. One more step is a real regression.
- **Tokens get 10% headroom in mock mode** because prompt text legitimately evolves (a reworded tool description). Larger growth is a cost regression on every request and should be a deliberate, reviewed baseline update.
- **Creator promotes add a tool or a prompt section by design,** which grows every prompt; 50% catches bloat without blocking the feature. Behaviour stays as strict as mock.
- **Live runs sample.** Medians of 3 with 25% headroom (and a 2k-token floor, so small tasks don't trip on a few hundred tokens) block real regressions without flapping. Golden divergence only warns live, because a real model may choose different tools and still be right.

### Trust
- **The gate always reads `gate.toml`, `baseline.json`, tasks and goldens from the trusted checkout** (main, or the `evals` path in the creator slot), never from the candidate's worktree. A change can't relax its own gate.
- **Updating the baseline is a separate, human-reviewed commit** (`pdh eval run --record-golden`, then `--update-baseline`). The self-hosting skill tells the agent never to touch `evals/` in the change being judged.

### Where the gate applies
- **Creator `plugin_promote`:** after the trial and the human's approval, before anything is mounted, the mock suite runs with the candidate slot layered over the suite's profile (`creator` thresholds). A block removes the installed copy, logs `eval.gate {passed:false}`, and leaves the live session untouched. The creator profile sets `evals = "../evals"` and `evals_required = true`; if the suite can't run, the promote is refused.
- **PDH branches built by PDH:** `self.eval` runs the candidate binary's `eval run --json` against the trusted suite, with its freshly built plugins, and gates the result. `self.merge` and `self.upgrade` require a passing gate for that exact commit and binary hash (ADR 0013).

## Consequences
- An intended behaviour change (a better prompt that takes fewer steps) passes. One that takes more steps needs the baseline updated in a reviewed commit first.
- Mock scripts fix the model's side, so the mock suite can't catch a change that only matters to a real model (for example, a confusing tool description). The live suite covers that at real cost, under the self-improvement budgets.
- Each Creator promote costs one suite run (about 10 s).

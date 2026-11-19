# 0009: Self-extension and its guardrails

Status: accepted (Phase 7, 2026-11-04)

## Context

Phase 7 lets PDH extend itself (docs/design.md, "Self-extension"):
- the system prompt is assembled from plugins;
- knowledge lives in skills loaded on demand;
- Creator mode adds tools for writing, building, trialling and loading new plugins in the running session.

A system that can change itself needs limits it can't talk itself out of. The design doc lists six; this ADR records how each is enforced and where.

## Decisions

### Prompt and skills

1. **`prompt-section@1`** is a collection, served by WASM plugins in a new `prompt-plugin` world (`sections(context) -> json`) and by native ones (skills, Creator).
   - **The adapter** tags every WASM section with the providing plugin's id.
   - **`prompt-assembler`** provides `prompt@1.assemble` (native, in the built-in profile layer, until ADR 0015 made it the WASM `plugins/prompt-assembler`):
     - it orders sections by `order`;
     - it estimates tokens as chars/4;
     - over the budget (default 6,000), it drops `optional` sections, lowest `priority` first;
     - it logs one `context.injected {kind: "prompt_section", plugin, section, tokens}` per section and `prompt.section.dropped` per drop, only when the assembled set changes.
   - **`loop-react`** no longer contains prompt text; it asks `prompt@1` (optional) and sends no system message without it. The Phase 3 text now lives in `prompt-base` (persona and tool-guidance sections, both overridable by config). `prompt-project-rules` adds `AGENTS.md`/`CLAUDE.md` as an optional, low-priority section, so it is the first to go when over budget.
2. **Skills:** the native `skills` plugin reads `SKILL.md` files (front matter `name`, `description`) from configured directories.
   - **What it provides:** `skill@1` (`list`, `get`), a prompt index of names and descriptions only, and the `load_skill` tool, which logs `context.injected {kind: "skill"}`.
   - **Path rule:** profile config strings starting with `./` or `../` are now made absolute against their layer file.
3. **The `pdh-plugin-authoring` skill is generated.**
   - **Source and output:** `SKILL.src.md` is prose with markers. `cargo pdh gen-skill` fills them from `core.wit` and the templates (`crates/pdh-templates`, which `cargo pdh new-plugin` and `plugin_scaffold` also use).
   - **Drift:** `--check` runs in CI and as an xtask test, so `just test` fails on drift. CI scaffolds and builds every world's template.

### Creator

4. **`pdh.creator`** (native, `crates/pdh-creator`) provides the eight tools and a prompt section describing the loop.
   - **Reach:** it touches the session only through `CreatorHost` (inspect, slot get/put/remove, the effective profile, the log, the session id), which the daemon implements.
   - **Build tree:** builds happen in `$PDH_HOME/creator/`, a cargo workspace seeded with `plugins/`' lockfile and a copy of the WIT.
   - **Lookup by name:** `plugin_trial` and `plugin_promote` accept a build id or a plugin name (its latest build).

### Guardrails

1. **WASM/process only:**
   - **What it can build:** Creator scaffolds only from the WASM templates and builds only `kind = "wasm"` manifests. `plugin_promote` installs only Creator's own builds.
   - **No host code through the build:** cargo runs build scripts and proc macros on the host, so the model may not write `build.rs`, `Cargo.toml`, `Cargo.lock` or `.cargo/`. Dependencies are fixed to the template set: serde, serde_json, wit-bindgen, wasip3.
   - **Out of reach:** native extensions and the kernel.
2. **Capability ceiling:**
   - **Packaging:** each build's manifest is clamped to `fs ⊆ {workspace:ro, workspace:rw}` with `net`, `env` and `exec` emptied, `log` off and `[events] subscribe` removed (both read the session; ADR 0015). What was dropped is reported (`capabilities_dropped`), so the model can ask.
   - **Widening:** `plugin_promote {widen}` re-adds capabilities, and the arguments are in the approval prompt the human answers.
   - **Trials** run on a copy downgraded to `workspace:ro`, in a child kernel with its own temp log and mock providers for everything the plugin requires. The live kernel is never touched.
3. **Mandatory approval:**
   - **Marking:** tool specs may set `requires_approval`. `plugin_promote` and `plugin_rollback` do. Promote is the only route to changing a slot (`policy@1`, the prompt, Creator included), so every such change passes here.
   - **Registry:** tool-registry turns a policy `allow` into `ask` for these and marks the request `guarded` (`tool.call.policy {guarded, policy_overridden}`). A policy `deny` still stands.
   - **No automatic yes:** automatic approval (`Approvals::Always`, `pdh run --yes`) refuses guarded requests, logged as `approval.resolved {approved: false, reason: "guarded: …"}`. Only an interactive answer can approve: the TUI, the native client, or `pdh run`'s stdin prompt.
   - **Limit:** policy config cannot change any of this. What remains outside it is a protocol client that answers `approval.respond` automatically; the TUI shows "only you can approve it" on guarded prompts.
4. **Provenance:** a promote needs a passing trial for the same artifact hash in the same session. It writes `provenance.json` next to the installed artifact (`$PDH_HOME/plugins/<name>/<hash12>/`) and logs `creator.promoted {slot, plugin, source_hash, artifact_hash, session, trial_seq, widened}`. Build and trial are logged too (`creator.built`, `creator.trial`), so any plugin traces back to the conversation that wrote it.
5. **Auto-rollback:** after mounting, the plugin must be Active and do its job in the live session: its tools must appear in the registry's `specs`, or its sections in `prompt@1`. Otherwise the slot's previous entry is restored (or the slot removed) and `creator.rolled_back {automatic: true, reason}` is logged. `plugin_rollback` undoes the last promote of a slot, using a per-slot history.
6. **`pdh --safe`** (for any command, passed to children as `PDH_SAFE=1`, and as `session.create {safe}`) composes without `$PDH_HOME/profile.patch.toml` or `--patch` files, and drops slots whose plugin lives under `$PDH_HOME/plugins` or `$PDH_HOME/creator`. A saved mode with created plugins therefore boots without them, and `session.started` records the drop as a layer.

## Consequences

- **`plugin_build` needs cargo and the `wasm32-wasip2` target on the machine.** It compiles from the local cache; the first build in a new home takes about a minute.
- **Tests:** they build real plugins with the scripted model, sharing `target/creator-tests`. They cover:
  - the full TODO-tool chain, including same-turn use;
  - a panicking plugin caught in trial and never mounted;
  - the terse section and a mode booted from it;
  - a guarded policy replacement refused under `--yes`, even with a policy that allows it;
  - auto-rollback after a failed health check;
  - `--safe` composition.
- **Not done yet:**
  - Creator process plugins (Creator builds WASM only);
  - a replay-with-the-new-plugin diff before asking (the design doc's optional step);
  - deleting old builds in `$PDH_HOME/creator/builds`.

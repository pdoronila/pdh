# PDH roadmap: from harness to software factory

Status: draft (2026-11-22). A plan, not a decision. Each workstream gets an ADR when it starts.

Progress:
- **Phase 1** (step A plus `sessions@1`) is built (ADR 0026): the `factory` patch, `.pdh/project.toml` checks, and a reviewer before a task merges.
- **Phase 2** (step B) is built (ADR 0027): pipelines as TOML or inline, with loops, fan-out, gates and resume after a restart, started by `pipeline.run`, `/pipeline` or the Pipelines tab.

## Where PDH is

- **Foundations:**
  - a tiny kernel and plugins in three forms (WASM, native, process), hot-reloadable;
  - an event log written before dispatch: replay, an index, OTel export, redaction.
- **Agents:**
  - providers and a router with budgets and fallback;
  - agents, codemax, policy and approvals, MCP, web search and fetch, hooks, compaction;
  - subagents in worktrees, the task list with merge, and the main session handing work to sessions.
- **Self-extension:** prompts and skills as plugins, Creator mode, the eval gate, and self-upgrade that keeps sessions alive.
- **Isolation:** `sandbox@1` with an Apple Containers backend (ADR 0006). Shell tools and process plugins run in a container per session; file, search, cargo and git tools still run on the host.
- **Clients:** the GUI (Settings, Models, connection light, terminal) and the TUI.

**What's missing** is the layer that runs work without you driving it: something that takes work in, runs it through defined stages in isolation, checks it independently, delivers it, and shows you the whole fleet.

## Goal and first milestone

**Goal:** PDH as a software factory. Work comes in (issues, schedules, CI failures), runs through a declared pipeline in sandboxed workers, is verified by checks and an independent reviewer, and lands as merged PRs. People approve only at the gates they choose.

**Milestone 1:** on one repo, a GitHub issue labelled `pdh` becomes a merged PR. The only human step is one approval. The work runs in an Apple container that the host daemon drives, with no keys inside it.

It needs workstreams 1–5 at their minimum. Everything else comes after.

## Workstreams

### 1. Pipelines (the biggest gap)
Main delegates through conversation. A factory needs work it can declare, resume and measure.

- **A `pipeline@1` service plugin and a `pipelines/<name>.toml` format.** Stages run in order or in parallel:
  - each stage is an agent turn (agent, prompt, tools, budget) or a check (command, eval);
  - each stage has inputs and outputs (spec, plan, diff, report), retries, a timeout and a gate (`auto`, `human`, `check`).
- **State lives in the log.** `pipeline.run.started`, `stage.started` and `stage.finished`, `gate.waiting` and `gate.passed`. A daemon restart or upgrade resumes the run (ADR 0013).
- **Built-in pipelines:**
  - `issue-to-pr`: spec → plan (codemax plan model) → implement (worktree) → check → review → PR;
  - `fix-ci`;
  - `refactor`.
- **Where it runs:** the main session can start and follow runs. In the GUI they're a pipeline view: stages as a strip, the current one live.

### 2. Work intake and triggers
- **`intake@1` providers:** GitHub Issues first, then Linear. They become a durable queue in `$PDH_HOME/queue`, with priority, labels and a per-repo concurrency limit.
- **Triggers:** a schedule (cron-style), webhooks (issue labelled, PR comment `/pdh …`, CI failed) and file watch. A trigger starts a pipeline run.
- **Unattended daemon:** a `launchd` agent, a startup check, and "running while you sleep" with the budgets as the hard stop.
- **Untrusted input:** issue and comment text is tagged like web fetches (ADR 0010). It is delivered as data, never as prompt sections.

### 3. Verification for any repo
- **Per-repo checks (`.pdh/project.toml`):** build, test and lint commands, acceptance checks, and the repo's own eval tasks. This generalizes PDH's eval gate (ADR 0012) to every gated repo.
- **A reviewer agent** that sees the spec and the diff but not the builder's reasoning, and answers approve, request changes or block, with findings. Its verdict is a gate.
- **Regression memory:** failures and how they were fixed become eval tasks for that repo.

### 4. Delivery
- **Branches and PRs:** push the branch and open the PR (`gh`/GitHub API through policy). Push stays guarded, and auto-push only happens on pipelines that allow it.
- **CI:** watch CI on the PR, and run the `fix-ci` pipeline on failure, with a limited number of attempts.
- **Review comments:** answering them (from the PR, or the reviewer agent) loops back into implement.
- **Merging:** a merge queue per repo, with a human approval gate by default and auto-merge only on pipelines that allow it.

### 5. Work in an Apple container
Today shell commands and process plugins run in a container per session (`sandbox-exec`, ADR 0006). For unattended work, everything that runs a program should run in the container.

- **The split:**
  - **The host daemon keeps the session:** the agent loop, the router and model calls (including `claude -p` on your plan through your keychain), policy, approvals and the log. The model never runs in the container, so no keys or logins go there.
  - **File tools stay on the host as WASM:** `tool-fs` and `tool-edit` can only touch the folders they're given (`fs = ["workspace:rw"]`) and can't start processes. The task's checkout is the same files on the host and in the container (a bind mount), so reading and editing there is already contained.
  - **Everything that runs a program goes through `exec@1`.** `tool-shell`, `tool-git`, `tool-search`, `tool-diagnostics` (cargo) and `hooks` already do. With the `exec` slot set to `sandbox-exec`, every one of them runs in the container: `build.rs`, proc macros, tests, git hooks.
- **No worker binary, locally.** The host drives the container with `container exec`, which already streams output. There's no `pdh worker`, no connection back and no token. A worker becomes necessary only for remote machines (workstream 9), where the checkout isn't shared. Then it should embed the existing WASM host and run the same plugin artifacts, still without a session or keys. If `container exec`'s per-command start proves too slow locally, measure before building one.
- **A clone per task, not a worktree.** A worktree's `.git` points into the main repo's `.git`, so git in the container would need that mounted read-write, and `rm -rf` there would take your whole history with it. Instead:
  - each task gets its own clone (`git clone --local`, cheap with hard links), and only that clone is mounted;
  - the host fetches the task's branch back from the clone to deliver it.
- **The container:**
  - one per task, running `container run` with only the task's clone bind-mounted read-write at `/workspace`;
  - a read-only root and a size-limited `tmpfs` for `/tmp`;
  - CPU, memory and pid limits;
  - labels `pdh.home=<hash of $PDH_HOME>` and `pdh.task=<id>`, which also close ADR 0006's leftover-cleanup gap.
- **The image** (`pdh-worker`, Linux arm64): `sh`, `git`, `rg`, and the project's toolchains (Rust, Node, Python) as layers or one image per project. The default Python image has no `cargo` or `rg`. It's built by `just worker-image`.
- **Guards:**
  - a container session can't be switched back to `host-exec`;
  - its plugins can't start host processes. `tool-ui` is the exception: its GUI screenshot is macOS-only, so it stays a host tool behind policy.
- **Things that talk to services** (opening a PR, pushing, calling an API) are host-side tools such as `pr.create` and `git.push`. They go through policy like everything else and use the host's credentials, so no token goes inside.
- **Networking:**
  - **Default:** host only (`pdh-none`). Fetches and searches are host tools.
  - **Opt in:** a pipeline can grant full network (`sandbox.network`, ADR 0006) for package installs.
  - **Gap:** an allowlist for registries (crates.io, npm) needs a host-side proxy, because the `container` CLI has no egress filter.
- **The one exception: Claude Code as the agent.** The `claude_code` external agent runs its own loop and tools, so inside a container it needs its login there.
  - **Opt in, per pipeline:** `CLAUDE_CODE_OAUTH_TOKEN` from `claude setup-token`, written to a `tmpfs` file at start. It's never in an image layer or the log, and redaction gets the value.
  - **Before relying on it:** check Anthropic's current terms for a token used this way.

  PDH's own agents never need this.
- **Lifecycle:**
  - create per task (or from a warm pool of N idle containers per image);
  - destroy on finish, or keep on failure for inspection, with a time to live;
  - remove leftovers at daemon start by the `pdh.home` label.
- **Protocol (additive):**
  - `container.list`, `container.inspect`, `container.stop`, `container.destroy`, `container.prune`;
  - `container.exec` (a terminal into it) and `container.logs`;
  - the image methods `image.list`, `image.build`, `image.pull`;
  - an event, `container.changed`.

#### What the container does and doesn't protect
**It protects:**
- **Your Mac's files outside the task's clone.** Each Apple container is its own small VM with a read-only root, so `rm -rf /` inside wipes nothing that matters.
- **Your keys and logins,** which are never inside.
- **Host processes,** and **the internet** while the network is host-only.
- **Fork bombs and runaway memory,** through the pid, CPU and memory limits.

So no command blocklists are needed inside it.

**It doesn't protect:**
- **The task's own clone.** The agent can delete or wreck its work. That's recoverable, because the clone is throwaway and your repo isn't mounted.
- **Disk space.** A bind-mounted clone can fill your disk. Watch its size, or give it a disk image with a quota.
- **Services on your Mac** listening on all interfaces (`0.0.0.0`): dev servers, databases, Docker. "Host only" means the container can reach them. Bind local services to `127.0.0.1`, which the container can't reach.
- **Anything in the clone,** including a checked-in `.env` or test credentials. With full network on, all of it can leave. So keep full network off by default, and add the allowlist proxy before granting it.
- **The paths that cross to the host:**
  - **Host tools can be misused:** `web.fetch` with data in the URL is an exfiltration channel even with the container's network off. `pr.create` and `git.push` publish. Policy and gates still matter for host tools.
  - **After the run:** code from the clone that later runs on your Mac (you building a merged change, a host-side check) runs unsandboxed. So the merge gate stays, and checks should run in containers too.
- **The agent doing legitimate-looking harm** within its scope, like a bad change or a misleading PR. That's what the reviewer and the gates are for.

### 6. Containers in the GUI
- **A Containers section** in the sidebar (under Agents), or a tab of the global panel next to Tasks.
- **One row per PDH container:**
  - state (running, idle in the pool, kept after failure, exited);
  - the task or pipeline stage and its session (click opens it);
  - image and tag, CPU and memory now and the limits, network (host only or full, with a lock icon), and age.
- **Row actions:**
  - **Open session**, and **Terminal**: a PDH terminal tab running `container exec -it … sh` (ADR 0020);
  - **Logs**, **Stop**, **Restart** (recreate from the image with the same worktree), **Destroy** (asks first if it holds unmerged work);
  - **Keep / Release** for failed ones.
- **The header and the connection light:** a containers count, and the connection light turns yellow when the container service is down (`container system status`) or a container is stuck.
- **Settings → Containers:**
  - images: build, pull, update, the default per project;
  - the pool size, default limits, and the time to live for kept containers;
  - whether the Claude Code agent may get its token inside;
  - the egress allowlist.
- **TUI:** `/containers` lists them, and `/container <id> stop|logs|shell`.

### 7. Approvals and fleet oversight
- **An approval inbox** across all sessions and pipelines: batch approve, approve with a note, filter by repo, and push to your phone (notifications, Remote Control).
- **A factory dashboard:**
  - runs in flight, by stage;
  - throughput per day, success rate, and cost and tokens per merged PR;
  - time per stage, and failures grouped by cause (a check failed, review blocked, budget, timeout, a provider error).

  Built from the index (ADR 0004), so it costs nothing extra to record.
- **Alerts** (a notification or a hook): a stuck stage, a budget near its limit, a failing pipeline repeating.

### 8. Knowledge per project
- **Project memory:** conventions, architecture notes and past decisions, kept by the agents (with review) in `.pdh/knowledge/` and loaded as prompt sections and skills.
- **Specs as documents** each pipeline run reads and updates, linked from the PR.
- **Learning from failures:** a recurring review finding becomes a project rule, or a hook.

### 9. Scale, distribution, trust
- **Remote workers:** the same worker image on another Mac or a Linux host (a Docker backend behind `sandbox@1`, the gap from ADR 0006), joined over an authenticated socket. The host daemon stays the one log and router.
- **Concurrency** per provider and per model from the router's rate-limit view, so a fleet doesn't trip 429s.
- **Plugin registry:** versioned, signed plugins and pipelines (provenance exists from Creator, ADR 0009). Profiles pin versions.
- **Reproducible runs:** pinned model ids, prompt-section hashes and plugin artifact hashes on every run, so `pdh replay` can rerun a pipeline stage.

## Where the code goes

No kernel changes. Most of this is plugins and config, with daemon work only where a plugin needs something only the daemon can do: start sessions, clone repos, run containers, listen for webhooks.

### Daemon services, plugin logic
The plugins that need daemon internals today (`tasks`, `orchestrator`, `selfhost`, `sandbox-apple`) are native plugins compiled into the daemon. Copying that pattern for pipelines and intake would mean rebuilding PDH to change them. Instead, the daemon exposes small services, and the logic is WASM or process plugins on top:

- **`sessions@1`:** start, send, read, wait. The orchestrator's `sessions.*` tools become a client of it.
- **`checkout@1`:** a clone per task, then fetch its branch back.
- **`container@1`:** start, list, stop, destroy, and exec a terminal (on top of `sandbox@1`).
- **`queue@1`:** a durable work queue with priority and per-repo limits.

Every call into them goes through the plugin's Context, so it is scoped and logged. Policy decides which plugins may call them, through the manifest's `require`. So the pipeline engine, intake providers, triggers and reviewer are hot-reloadable plugins you or Creator mode can swap. The daemon holds only the parts that need its privileges.

### By workstream

| Workstream | Plugins and config | Daemon | Clients |
|---|---|---|---|
| 1. Pipelines | the pipeline engine (on `sessions@1`); `pipelines/*.toml` | resume runs at startup; `pipeline.*` methods | pipeline view |
| 2. Intake and triggers | GitHub and Linear providers (WASM or process, on `queue@1`); a schedule plugin | a webhook listener next to the WebSocket; `pdh daemon install` (launchd) | — |
| 3. Verification | `.pdh/project.toml` checks as a tool over `exec@1`; the reviewer is an agent file plus a pipeline stage | the per-repo eval gate (today's `eval.rs` made general) | — |
| 4. Delivery | PRs and CI through a GitHub tool plugin, or the GitHub MCP server via `mcp-bridge`; a guarded `git.push` in `tool-git` | the merge queue (an extension of `tasks`) | — |
| 5. Containers | `sandbox-apple`: containers per task, labels, cleanup; the image is a Containerfile plus a `just` recipe | `checkout@1`, `container@1`; the "no host exec" guard when composing; `container.*` methods | — |
| 6. Containers view | — | — | GUI section, Settings → Containers, TUI `/containers` |
| 7. Inbox and dashboard | the dashboard as a UI plugin (like `cost-panel`) | queries over the index | the approval inbox |
| 8. Project knowledge | prompt sections and skills | — | — |
| 9. Scale | a Docker backend for `sandbox@1` | remote workers, a plugin registry | — |

## Order of work

| Step | Delivers | Workstreams |
|---|---|---|
| A | `.pdh/project.toml` checks + reviewer agent, on host | 3 |
| B | `sessions@1`, then `pipeline@1` with `issue-to-pr` as a plugin, started by hand from Main | 1 |
| C | `checkout@1` and `container@1`, a container per task with `sandbox-exec`, worker image, lifecycle and guards | 5 |
| D | Containers in the GUI and Settings | 6 |
| E | GitHub intake, the label trigger, PR + CI watch | 2, 4 |
| F | **Milestone 1** end to end on one repo | 1–6 |
| G | Approval inbox + factory dashboard | 7 |
| H | Project memory, schedules, remote workers, registry | 8, 9 |

C and D can be built alongside A and B: they only meet at "which session runs where".

## Open questions
- Is `container exec`'s per-command start fast enough for chatty tools (search, git status)? Measure before building a resident `pdh worker` for local containers. Remote workers need one regardless.
- Toolchains: one fat image, or one per project built from `.pdh/project.toml`? Per project is cleaner but slower to start; a warm pool hides some of that.
- Egress allowlist: run our own proxy, or wait for the `container` CLI to get filtering?
- Claude Code as the agent inside a container is the only case that needs a login there. Is it worth supporting, or should Claude Code always run on the host against a container-backed workspace?
- Kernel budget: everything above is plugins, protocol and clients. None of it should need kernel changes. If one does, it needs an ADR.

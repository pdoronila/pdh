# 0006: Sandbox and supervised process plugins

Status: accepted (Phase 6, 2026-11-04)

## Context

Through Phase 5:
- `tool-shell` ran `sh -c` on the host behind a policy `ask`.
- Process plugins ran unsandboxed, and a crash left their services dead until the next remount.

Phase 6 adds a sandbox service with a provider for macOS, and supervision for process plugins. The design doc has already chosen Apple Containers first and Docker later, both behind `sandbox@1`.

## Decisions

1. **`sandbox@1`: JSON at the kernel boundary, no provider types.**
   - **Methods:**
     - `default {}` returns the session's tool container.
     - `create {image?, mounts?, network?}` returns `{sandbox_id}`.
     - `exec {sandbox_id, argv | cmd, cwd?, env?, call_id?, cause?, timeout_s?}` returns `{exit_code, timed_out, output}`. Lines stream as `tool.call.output`, the same shape as `exec@1`.
     - `copy_in {sandbox_id, host_path, guest_dir}`, `copy_out {sandbox_id, guest_path, host_dir}` and `destroy {sandbox_id}`.
   - **Inside Rust, a `Backend` trait has three operations:** `create(spec)`, `command(id, argv, cwd, env, stdin) -> tokio::process::Command` and `destroy(id)`. Exec with streaming, copy via tar on both sides, and process-plugin launching are all built on `command`. A Docker backend is therefore `docker run -d …` / `docker exec -i …` / `docker rm -f`, a few dozen lines with nothing else changing.
2. **One container per session and image, reused.**
   - **Ownership:** `Sandboxes` holds one session's containers. It creates them on first use and reuses them for every tool call.
   - **Recreation:** a container is recreated only when a caller needs a mount or network setting it lacks; the old mounts are kept.
   - **Logging:** every creation and teardown is logged (`sandbox.created {backend, image, network, mounts}`, `sandbox.destroyed`) no matter who triggered it, through an event sink the daemon wires to the kernel.
   - **Cleanup:** sessions destroy their containers on close.
3. **Apple Containers backend.** The `container` CLI 0.9 is shelled out to; there is no Rust SDK.
   - **Run flags:** `container run --detach --read-only --tmpfs /tmp`, with the workspace bind-mounted read-write at `/workspace` and plugin directories read-only under `/plugins/<name>`. Containers get a `pdh.session=<id>` label and `HOME=/tmp`, and run `sleep infinity`.
   - **Limits:** `--memory`, `--cpus` and `--ulimit nproc=`.
   - **Network off** means joining `pdh-none`, a network created once with `--internal` (host-only). The container can reach the host but not the internet. That is the strongest "off" the CLI offers today, and the tests check that an outbound connect fails.
   - **Network on** happens only when asked for *and* `policy@1` allows the synthetic tool call `sandbox.network`. The decision is logged (`sandbox.network {granted}`). A profile asks with `network = true` on the sandbox slot.
   - The default image is `docker.io/library/python:3.13-slim`. It has `sh` for `tool-shell` and Python for script plugins.
4. **`exec@1` via the sandbox.** A native `sandbox-exec` plugin provides `exec@1` on top of `sandbox@1`. `tool-shell` is unchanged; a profile (or a patch) picks `host-exec` or `sandbox-exec` for the `exec` slot.
5. **Process plugins.**
   - **Manifest `[sandbox]`:**
     - `mode = "required" | "preferred" | "host"` (default `preferred`);
     - `image`, `network`, `memory_mb`, `cpus`.
   - **Placement:** with a sandbox in the profile, `preferred`/`required` plugins are launched as `container exec --interactive …` in the container for their image, cwd `/plugins/<name>`, and are told `workspace = /workspace` in `initialize`. Without a sandbox, `required` is a load error.
   - **Host plugins:** `host` plugins run on the host: `model-claude-sdk` and `subagent-claude`, whose `claude` binary is macOS-native and logged in through the user's keychain. Their own safety comes from policy (`ask` for `claude.*`) and Claude Code's permission mode.
   - **Plugin network** needs the manifest to ask *and* the sandbox slot to set `plugin_network = true`.
6. **Supervision** (`pdh-proc-host`).
   - **Structure:** each mount owns a supervisor task, and provided services hold a `watch` on the current connection (`Up | Restarting | Failed`). A restart is therefore invisible to the kernel: no remount, no dependent churn.
   - **On exit:**
     - every in-flight call fails with `process plugin crashed (exit N | signal N)`, so tool-registry records `tool.call.finished {status: "error"}`;
     - the supervisor logs `plugin.process.exited {code, signal, in_flight}`;
     - it restarts after a backoff (0.2 s doubling to 5 s, reset after 30 s of uptime), re-sends `initialize` and logs `plugin.process.restarted {attempt}`.
   - **Waiting:** calls made while restarting wait up to 10 s.
   - **Giving up:** more than 5 exits in 60 s logs `plugin.failed` and stops. The plugin's tools then disappear from `specs`, so a model calling one gets "unknown tool" rather than a hang.
   - **Workspace path:** `initialize` now carries `workspace` (the host path, or `/workspace` in a sandbox).
7. **The local backend** runs on the host with guest paths mapped to their mounts. It provides **no isolation**. It exists so the contract runs in CI (Linux has no Apple Containers) and on machines without a runtime. Its `isolated()` is false, so process plugins get host paths.

## Consequences

- **CI:** Apple-specific tests run only when `container system status` reports the service up; CI runs the contract on the local backend.
- **Verified on this machine with `container` 0.9:**
  - read-only root, writable workspace, network off by default and on when granted;
  - container reuse, and copy in/out (a broken pipe at the end of a tar stream is expected and tolerated);
  - the Python plugin restarting inside the VM;
  - `sh test.sh` through `sandbox-exec`.
- **Not done yet:**
  - the Docker backend;
  - removing leftover containers at daemon start after a crash. Sessions clean up on close, and `AppleContainers::remove_labelled` exists, but the label doesn't yet say which `$PDH_HOME` owns a container, so a daemon can't tell its own leftovers from another daemon's live ones;
  - a per-call network grant (the grant is per container).

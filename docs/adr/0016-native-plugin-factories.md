# 0016: Native plugins register factories; the daemon names none

Status: accepted (2026-11-19)

## Context

After ADR 0015, the native plugins left are the ones that need host access: the tool registry, host and sandbox exec, the sandbox backends, credentials, subagents, self-hosting and Creator. The daemon still built them with a `match` on their profile names in `Session::load`, each arm reaching into the session's internals. Adding or removing a native plugin meant editing session start-up. That is the opposite of the kernel's model (docs/design.md, Kernel), where the host knows services, not plugins.

## Decisions

1. **Factories.** `pdh_native::Factory { name, build }`, where `build(&NativeHost, name, config) -> Result<Arc<dyn Plugin>, String>`. A name ending in `*` matches by prefix (`sandbox-*`); exact names win. Each crate with native plugins exports `factories()`: `pdh-native` (`tool-registry`, `host-exec`), `pdh-sandbox` (`sandbox-exec`, `sandbox-*`), and the daemon (`credentials`, `selfhost`, `subagent`, `creator`, in `crates/pdh-daemon/src/natives.rs`).
2. **`Natives`** is the list a daemon assembles from those (`crate::natives::natives()`). `native = "<name>"` in a profile is looked up there; an unknown name fails with the list of known ones.
3. **`NativeHost`** replaces `NativeDeps`. It carries what every native plugin may use (kernel, log path, workspace, session id, `$PDH_HOME` with `config.home` overriding it) and typed extensions, added by the session for the plugins that need them:
   - `pdh_sandbox::Sandboxes`, when the profile has a sandbox slot;
   - `pdh_native::Replay`, the recorded tool calls of a `pdh replay`;
   - the daemon's `SessionParts`: profile path, client env, approval mode, child-session runner, upgrader, keychain, redactor and a handle to the session (Creator drives it).

   A factory that needs an extension and finds none returns an error, so the slot fails to load with a reason.
4. **Sandbox backends** are chosen by `pdh_sandbox::for_slot(name, config, ...)`, not by the daemon. The session creates them before mounting anything because process plugins run inside them.

## What still names plugins, and why

- **Profile migration** (`Profile::migrate`, ADR 0015) maps old native names to WASM plugins. It is a compatibility table and shrinks as old snapshots age out.
- **Agents** (`agent.rs`) write their models and budgets into the router's config, and **subagents** drop the `subagent` slot from child profiles. Both are configuration of a known service shape, not loading.

## Consequences

- A native plugin is added by writing its factory and listing the crate's `factories()` in `natives()`. Session start-up does not change.
- Extensions are typed (`TypeId`), so a missing one is a load error, never a wrong value.
- `Natives` can be built differently per daemon, for example a test daemon without self-hosting.

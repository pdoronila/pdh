# 0001: Kernel runtime model

Status: accepted (Phase 1, 2026-11-03)

## Context

docs/design.md specifies what the kernel owns (scopes, plugin and service
registries, the bus) but not how mounts, disposal and plugin calls interleave.
Phase 1 had to choose, and the proptests depend on the choice being
deterministic.

## Decisions

1. **One actor task owns the plugin registry.** `Kernel` is a handle that sends
   commands (mount, unmount, replace, settle, snapshot, shutdown); the actor
   runs them one at a time, awaiting disposal inline. Ordering is therefore
   total and reproducible. A slow disposal (up to the grace period) delays
   later commands; that is accepted.

2. **`Plugin::apply` is synchronous.** Plugins start async work with
   `Context::spawn`. This keeps `Context` methods synchronous behind one
   `std::sync::Mutex` (service registry + bus + log sink), which is never held
   across an await, a disposer or a handler.

3. **Emit holds the lock across seq assignment, log append and dispatch.**
   Dispatch is `try_send` only, so the lock is short and log order equals
   dispatch order for every subscriber. A full channel drops the event and
   counts it; `bus.lagged { subscriber, pattern, plugin, dropped }` is emitted
   once the subscriber accepts an event again or is removed. A subscriber
   that never recovers reports when its scope is disposed.

4. **Provider changes are coalesced and flushed at fixed points:** after a
   successful `apply` (before its `plugin.mounted`), after each dispose except
   the one being replaced, and at the end of each command. A replace therefore
   logs one `service.provider.changed { old: A, new: A2 }`, and the sequence
   is `unmounted dependents` -> `unmounted A` -> `changed A->A2` ->
   `mounted A2` -> (debounce) -> `mounted dependents`. A failed apply's
   provides net out and are not reported. Collection adds and removals are
   reported individually.

5. **Requires are checked against actual providers, not manifests.** A plugin
   mounts when every `require` has a registered provider. For a collection,
   one provider suffices; dependents are disposed only when the last provider
   goes. Admission (conflicts, cycles) uses manifests of live plugins,
   including Pending ones, so cycles are caught before anything mounts.

6. **`optional` dependents are not remounted.** They should `inject` at call
   time rather than caching a service.

7. **Remount wave.** A mount whose requires are met applies immediately.
   Plugins requeued or newly unblocked wait for a debounced wave (default
   100 ms, reset by each mutating command) that mounts them in dependency
   order. `settle()` runs the wave immediately.

8. **`Failed` is terminal until the plugin is mounted again.** Failure
   disposes the partial scope so nothing it registered survives.

9. **`Kernel::head_seq()`** exposes the last written seq under the kernel
   lock, so hosts (the daemon's `session.attach`) get the log head without
   re-reading the file; a value read right after `subscribe` splits events
   into <= head (already in the log) and > head (delivered live).

## Deferred

- **Service-call logging.** design.md says the kernel logs every service call.
  Phase 1 logs bus events only; service-call records arrive with the
  tool-registry in Phase 3, or as a logging `ServiceObj` wrapper if needed
  earlier.
- **Fsync policy.** The kernel fsyncs on `flush_log()` and shutdown. Turn
  boundaries belong to the agent loop, which will call `flush_log()`.
- **Blocking tasks.** Abort lands at a task's next await. A task that never
  yields is given a second grace period and then abandoned.

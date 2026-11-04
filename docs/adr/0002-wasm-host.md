# 0002: WASM host

Status: accepted (Phase 2, 2026-11-03)

## Context

Phase 2 loads WASM components as kernel plugins and hot-reloads them.
docs/design.md fixes the target (WASI 0.3, component-model async, wasmtime
46+) and the reload flow, but not how the toolchain gets there today or how a
component maps onto the kernel's `Plugin` and `ServiceObj`.

## Decisions

1. **Toolchain.**
   - **Host:** wasmtime and wasmtime-wasi are pinned at `=50.0.1`. wasmtime 50 needs rustc 1.97 or newer, so `rust-toolchain.toml` pins `1.99` and lists the `wasm32-wasip2` target.
   - **Guests:** built with `wit-bindgen =0.63.0` (feature `async-spawn`) for **`wasm32-wasip2`**. rustc has no `wasm32-wasip3` target yet. wit-bindgen emits the 0.3 async ABI for WIT `async func`s, and rustc's `wasm-component-ld` produces the component, so no `cargo-component` or adapter step is needed.
   - **Workspace:** guests live in `plugins/`, a separate Cargo workspace whose `.cargo/config.toml` sets the target. The root workspace excludes it.

2. **WIT vs bindgen.** The design's WIT went through `bindgen!` unchanged except for:
   - `message.content` is now `list<content-part>` (text, or an image as a blob hash plus media type), as the design text asks; the sketch had `json`.
   - `types` and `host` are generated once, in `pdh_wit::tool`, and the other four worlds reuse them via `with:`. Each world does not get its own copy of the `host` trait.
   - `call-service` is the only async host import. wasmtime generates it on a `HostWithStore` trait that takes an `Accessor`; the implementation clones the `Context` out of the store before awaiting.

3. **One store per mount, created lazily, calls serialized.** `apply` is synchronous (ADR 0001) and instantiation is async, so the instance is created on the first service call, inside the caller's task. A `tokio::Mutex` serializes calls into a store, and fuel is refilled per call. Disposal cancels the scope's token: calls in flight end with `aborted_by_reload`, and the store is dropped with the last reference to the service.

4. **Streaming stops at the plugin boundary for now.**
   - `invoke` drives `call_invoke` inside `run_concurrent`. The host pipes the `stream<string>` into a `StreamConsumer` that forwards each chunk to an mpsc channel, and pipes the `future<tool-result>` into a `FutureConsumer`.
   - Each chunk is emitted as `tool.output.chunk` through the plugin's `Context`, so it is logged before dispatch.
   - The kernel's `ServiceObj` is request/response, so the call returns `{ result, chunks }`. Streaming to callers belongs to the tool-registry in Phase 3.

5. **Capabilities.** Everything is denied by default: no preopens, sockets, env, args or stdio.
   - **`fs`:** `workspace:ro|rw` preopens the host workspace at `/workspace`.
   - **`net`:** `host:port` entries (`*` matches any host or port) gate sockets through `socket_addr_check`. Host names are resolved once, at load.
   - **`exec`:** recorded (in `plugin.capabilities`) but grants nothing, because WASI cannot spawn processes. Process execution will go through `sandbox@1` via `call-service`.
   - **Linking:** both WASI p2 and p3 are linked, so std-using guests link. What they can reach is still decided by the `WasiCtx`.

6. **Validate before touching anything.** `WasmHost::load` does all of the following without running guest code:
   - parse the manifest (unknown fields rejected);
   - check `kind` and `world`;
   - resolve capabilities;
   - validate config against its JSON Schema;
   - hash the artifact (blake3);
   - compile;
   - type-check the world's exports (`ToolPluginPre::new`).

   Any failure is a `LoadError`, and a running version is untouched.

7. **Reload reuses `Kernel::replace`.**
   - **Watching:** `notify` on the plugin directory, with a 250 ms quiet-period debounce. Each burst emits `plugin.changed`, then reloads.
   - **Failure:** a failed load emits `plugin.reload.failed` with old and new hashes.
   - **Success:** `replace` disposes dependents first, then the old version. It reports one `service.provider.changed`, mounts the new version (`plugin.mounted` carries the artifact hash), and remounts dependents after its 100 ms debounce. The host then emits `plugin.reloaded` with both hashes.
   - **No-op:** an unchanged hash (a touch) does nothing.

8. **Kernel change: `ProviderRef.artifact_hash`.** A rebuild usually keeps the plugin's id and version, which made the kernel coalesce the swap into "no provider change". `ProviderRef` now carries the artifact hash, so the log shows exactly which build provides each service. This is the only kernel change in Phase 2.

9. **Loader adapters exist only for `tool-plugin`.** Host bindings exist for all five worlds. Loading any other world returns `UnsupportedWorld` until that world has its first plugin.

## Consequences

- Cold builds pull in wasmtime (about 1–2 min). The integration tests build guests into `target/plugin-tests*` and share incremental state.
- The installed `wasm-tools` (1.240) cannot read components built with the newer async encoding. Use wasmtime, or `wasm-tools` ≥ 1.263, to inspect them.

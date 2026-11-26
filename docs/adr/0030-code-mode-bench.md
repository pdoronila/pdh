# 0030 bench: JS engines for code mode (Phase 0)

Measured 2026-11-26 for ADR 0030. Scratch crates lived in `/tmp/pdh-codemode-bench` and are not in the repo; this file has everything needed to rebuild them.

## Result

| Engine | Builds for `wasm32-wasip2` | .wasm (release) | .wasm (`wasm-opt -Oz`) | Compile | Cold instantiate | First script | Cold total | Warm script (mean of 20) | Fuel, first script | Fuel, warm script |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| QuickJS (`rquickjs` 0.14.0) | yes (see note 1) | 825,607 B | 734,893 B | 103 ms | 0.02 ms | 0.20 ms | **0.22 ms** | 0.068 ms | 3.10 M | 1.01 M |
| Boa (`boa_engine` 0.22.0) | yes | 4,057,589 B | 3,455,645 B | 366 ms | 0.05 ms | 0.44 ms | **0.49 ms** | 0.246 ms | 5.61 M | 3.07 M |
| Javy | not run | | | | | | | | | |

- Times are from the unoptimized release component; the `-Oz` builds time the same within noise (QuickJS 0.22 ms cold, Boa 0.49 ms) and use about 2-3% less fuel (3.04 M / 5.43 M first script).
- **Cold total** = instantiate + first script, the decision rule's number. "First script" includes engine start-up (runtime, context, globals, prelude), because each guest builds its engine on the first `run`. The two are medians of 10 rounds, each with a fresh `Store` and instance.
- **Compile** is `Component::new` once, no cache. PDH has wasmtime's on-disk cache (`HostConfig::cache_dir`), so this cost is paid once per build, not per session.
- **Fuel** is `Store::get_fuel` before minus after the `run` call. PDH's default budget is 10,000,000,000 per call (`HostConfig::default_fuel`), so this script uses about 0.03% (QuickJS) or 0.06% (Boa) of it.
- Both engines returned the same string: `{"files":["a.txt","b.txt","c.txt"],"total":150,"lines":[3,3,3],"todo":["// TODO: fix a.txt","// TODO: fix b.txt","// TODO: fix c.txt"]}`.
- Clean build of each guest workspace member, dependencies included: QuickJS 11 s (plus the SDK download), Boa 41 s.

**Decision rule** (from the task): pick QuickJS if it builds and cold start is under 50 ms, else Boa if under 150 ms. QuickJS builds and its cold start is 0.22 ms, so **QuickJS (`rquickjs`) is chosen**. Boa also meets its bar easily; it is the fallback if the C toolchain becomes a problem.

### Notes
1. **QuickJS needs a C toolchain for wasi, and `rquickjs-sys` fetches one.** No `WASI_SDK_PATH`/`WASI_SDK` was set, no wasi-sdk or wasi-libc was installed (only Homebrew `llvm@20`, which has no wasi sysroot). The build still worked: `rquickjs-sys` 0.14.0's `build.rs` downloads wasi-sdk 24.0 with `curl` into its `OUT_DIR` (`https://github.com/WebAssembly/wasi-sdk/releases/download/wasi-sdk-24/wasi-sdk-24.0-arm64-macos.tar.gz`, 103 MB) unless the `WASI_SDK` env var points at one. For PDH that means a network fetch during `just plugins` on every clean target. Phase 2 should set `WASI_SDK` (a pinned, checksummed SDK fetched once by a script, or a vendored path) so plugin builds stay offline and reproducible.
2. **Imports.** Both components import only `wasi:io`, `wasi:clocks`, `wasi:cli` (Rust std on wasip2); Boa also imports `wasi:random/random` and `wasi:random/insecure-seed` (hash maps, `Math.random`). With the default-deny `WasiCtx` used here, and in PDH's host, none grants filesystem, network or environment access.
3. **Async host calls.** The bench's host import is synchronous and the stub `tools.fs.read` wraps its answer in a resolved Promise, so the numbers cover engine cost, `async`/`await`, `Promise.all`, object building and `JSON.stringify`, but not a real pending host future. The QuickJS guest was built with `rquickjs`'s `futures` feature (Rust futures as JS promises) and it compiled for `wasm32-wasip2`; driving those futures under wit-bindgen's async executor (WASI 0.3) is Phase 2's first job.
4. **Limits hooks.** QuickJS has `Runtime::set_interrupt_handler` (called periodically during execution; return true to stop) and `set_memory_limit` (used here, 32 MB). Boa 0.22 has `RuntimeLimits` (loop iterations, recursion, stack) but no periodic interrupt callback for a deadline.
5. **Javy** (c) was skipped: `javy` is not installed (`which javy` finds nothing). It is QuickJS too, so its numbers would be close to row 1's.
6. `Context::full` was used for QuickJS and `Context::default` for Boa, so both include `Date` and `Math.random`. The real plugin builds a context without them (decision 1 of the ADR); that only makes start-up cheaper.

## Machine and versions
- `uname -m`: `arm64`; `sysctl -n machdep.cpu.brand_string`: `Apple M4`; macOS (Darwin 25.5.0).
- rustc 1.99.1 (the repo's `rust-toolchain.toml`, `channel = "1.99"`, target `wasm32-wasip2`).
- Host: `wasmtime` / `wasmtime-wasi` =50.0.1 (as in the repo's `Cargo.lock`), features as in the root `Cargo.toml` minus `cache`; `tokio` current-thread runtime.
- Guests: `wit-bindgen` =0.63.0 (as in `plugins/Cargo.toml`), `rquickjs` 0.14.0 (`default-features = false, features = ["futures"]`), `boa_engine` 0.22.0 (`default-features = false`). Release profile as in `plugins/Cargo.toml` (`opt-level = "s"`, `lto = true`, `strip = true`) plus `codegen-units = 1`.
- `wasm-opt` version 133 (binaryen release tarball, sha256 checked); `wasm-tools` 1.240.0.

## What was built

The WIT world (`wit/world.wit`):

```wit
package bench:js;

world js-tool {
  import host-call: func(name: string, input: string) -> string;
  export run: func(script: string) -> string;
}
```

Each guest keeps one engine per instance in a `thread_local`, created on the first `run`. Start-up registers a global `__host` that calls the `host-call` import, then evaluates this prelude:

```js
globalThis.tools = { fs: {
  read: (i) => new Promise((res) => res(JSON.parse(__host("fs.read", JSON.stringify(i))))),
} };
```

`run` evaluates the script to a Promise, runs the job queue until it settles (`Promise::finish` in rquickjs; `Context::run_jobs` and `JsPromise::state` in Boa) and returns the string.

The script (three tool calls, two in parallel and one chained):

```js
(async () => {
  const [a, b] = await Promise.all([tools.fs.read({path: "a.txt"}), tools.fs.read({path: "b.txt"})]);
  const c = await tools.fs.read({path: a.next});
  const files = [a, b, c];
  const out = {
    files: files.map(f => f.path),
    total: files.reduce((n, f) => n + f.size, 0),
    lines: files.map(f => f.text.split("\n").length),
    todo: files.flatMap(f => f.text.split("\n").filter(l => l.includes("TODO"))),
  };
  return JSON.stringify(out);
})()
```

The host (`host/src/main.rs`): an `Engine` configured like `crates/pdh-wasm-host/src/engine.rs` (`wasm_component_model`, `wasm_component_model_async`, `concurrency_support`, `consume_fuel`), a linker with `wasmtime_wasi::p2::add_to_linker_async` and `p3::add_to_linker` plus the bindgen world (`exports: { default: async }`), and per store a default-deny `WasiCtxBuilder::new().build()`, a 64 MB `StoreLimits` memory cap and 10,000,000,000 fuel. The `host-call` stub answers `fs.read` with `{"path", "size", "text" (three lines, one with TODO), "next": "c.txt"}` and counts calls (asserted to be 3). It times `Component::new`, then 10 rounds of fresh store + `instantiate_async` + first `call_run`, then 20 warm `call_run`s on one instance (asserting the same result each time).

## Commands

```sh
mkdir -p /tmp/pdh-codemode-bench && cp rust-toolchain.toml /tmp/pdh-codemode-bench/
# guests/ is a cargo workspace (members qjs, boa) with .cargo/config.toml: [build] target = "wasm32-wasip2"
cd /tmp/pdh-codemode-bench/guests
cargo build --release -p bench-qjs     # downloads wasi-sdk 24 (note 1)
cargo build --release -p bench-boa
mkdir -p ../out
cp target/wasm32-wasip2/release/bench_qjs.wasm ../out/qjs.component.wasm
cp target/wasm32-wasip2/release/bench_boa.wasm ../out/boa.component.wasm

# -Oz: link the core module without componentizing, optimize, componentize again
cargo rustc -q --release -p bench-qjs -- -C link-arg=--skip-wit-component
cp target/wasm32-wasip2/release/bench_qjs.wasm ../out/qjs.core.wasm
cargo rustc -q --release -p bench-boa -- -C link-arg=--skip-wit-component
cp target/wasm32-wasip2/release/bench_boa.wasm ../out/boa.core.wasm
cd ../out
for e in qjs boa; do
  wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext \
    --enable-mutable-globals --enable-multivalue --enable-reference-types \
    $e.core.wasm -o $e.core.oz.wasm
  wasm-tools component new $e.core.oz.wasm -o $e.oz.component.wasm
done

cd /tmp/pdh-codemode-bench/host && cargo build --release
cd /tmp/pdh-codemode-bench
for f in qjs boa qjs.oz boa.oz; do ./host/target/release/bench-host out/$f.component.wasm; done
```

Raw output (unoptimized components):

```
file          out/qjs.component.wasm
size_bytes    825607
compile_ms    103.5
instantiate_ms(median of 10)  0.02
first_script_ms(median of 10) 0.20
cold_total_ms(median of 10)   0.22
warm_script_ms(mean of 20)    0.068
fuel_first    3095013
fuel_warm     1011736

file          out/boa.component.wasm
size_bytes    4057589
compile_ms    366.0
instantiate_ms(median of 10)  0.05
first_script_ms(median of 10) 0.44
cold_total_ms(median of 10)   0.49
warm_script_ms(mean of 20)    0.246
fuel_first    5613652
fuel_warm     3072043
```

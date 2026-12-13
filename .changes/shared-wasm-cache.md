---
workspace: patch
---
Faster tests and dev builds: `PDH_WASM_CACHE` points every process at one wasmtime compilation cache (the test suites set it), and Cranelift is optimized in dev builds.

# mini-pdh

A small agent harness used as an eval fixture.

- `crates/log`: the append-only event log. Every event gets the next seq.
- `crates/kernel`: scopes and the event bus. The kernel knows nothing about
  tools. Every event is written to the log before it is dispatched.
- `crates/tools`: the tool registry, built on the kernel.

Run `cargo test --workspace` before you finish. No dependencies outside the
workspace.

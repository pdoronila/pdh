# 0008: Native client on plain GPUI

Status: accepted (Phase 6, 2026-11-04)

## Context

The design doc lists three native options and leaned toward the first:

| Option | What you get | Cost |
| --- | --- | --- |
| A. PDH as a pumi plugin | Tabs, panes, Ghostty terminals, agent status for free | A very young app with one main author; GPL-3.0 app around the plugin; TypeScript plugins on Bun |
| B. Standalone app on `pumi-gpuix` + `pumi-ui-proto` | A React/TS UI on GPUI with Apache-2.0 parts | Build the window shell yourself; renderer API may churn |
| C. Plain GPUI | All Rust, no JS runtime, fewest moving parts | Most UI code to write |

Re-checked when Phase 6 started (2026-11-04):
- **pumi:** about 50 stars and very active. Its crates are not on crates.io (git dependencies only), the app is GPL-3.0, and plugins are TypeScript on Bun.
- **`gpui` 0.2.2:** published on crates.io (2026-10-30). It builds here with Xcode and the Metal toolchain, and has a `test-support` feature for headless tests. `gpui-component` 0.9 is not built against the published `gpui`.

## Decision

Option C, plain GPUI (`clients/gui`, binary `pdh-gui`), chosen with the user:

- **Versioned and stable:** published, versioned crates (pinned `=0.2.2`) rather than git dependencies on a fast-moving app.
- **No new runtime or licence:** no JavaScript runtime in the client and no GPL host app.
- **The view tree stays PDH's contract:** the GPUI renderer draws the same `pdh_protocol::view::Node` trees as the TUI, through the shared `pdh_client::view_model`. Rendering them in React (options A and B) would fork the renderer per stack.
- **Outside the kernel either way:** the client is just another protocol client, using `pdh-client` underneath like the TUI and `pdh run`.

**Shape:**
- **Daemon connection:** a tokio runtime thread owns the connection. The GPUI side exchanges commands and updates with it over tokio channels.
- **Window contents:** a session sidebar, the transcript (collapsible tool calls), an approval bar with Approve/Deny, a composer, and a Panels column for UI plugin views.
- **Platforms:** macOS only for now. On other platforms the binary prints a pointer to `pdh tui`, and `gpui` is a macOS-only dependency, so the Linux CI job still builds the workspace.

## Consequences

- **More UI code is ours.** The composer is a minimal key-capture field: no selection, no IME, no clipboard. A real text input means adopting GPUI's `EntityInputHandler` (its `input` example) or a component library once one targets the published `gpui`.
- **Option A stays possible later:** a pumi plugin would be another protocol client and can be added without touching PDH.
- **Crate name:** the package is `pdh-gui` because `pdh-native` already names the native-plugins crate.

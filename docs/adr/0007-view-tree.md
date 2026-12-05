# 0007: UI plugins and the view tree

Status: accepted (Phase 6, 2026-11-04)

## Context

Plugins can't call a UI toolkit. The design doc specifies a declarative view tree that each frontend renders natively, with v1 node types `panel`, `text`, `markdown`, `stat`, `list`, `table`, `diff`, `terminal`, `button` and `form`. Phase 6 needs one plugin (`cost-panel`) to render unchanged in the TUI and the native client.

## Decisions

1. **The `ui-contribution` WIT interface** (world `ui-plugin`) has these exports:
   - `views()`;
   - `subscriptions() -> list<string>` (topic globs);
   - `on-event(event json) -> bool` (true if a re-render is needed);
   - `render(view, state) -> json`;
   - `command(name, args) -> result<json, string>`.

   A UI plugin is a fold over session events plus a pure render.
2. **State is rebuilt from the log.**
   - **On mount:** the host adapter subscribes to the bus, replays the session's history (flushed first) into `on-event`, publishes, then feeds live events, deduplicated by seq. A remount, a resume or a reload therefore shows the same panel.
   - **Own events are skipped:** the plugin never sees events it emitted itself.
3. **Publishing:**
   - **Renders** are debounced at 250 ms. Each view's tree is emitted as `ui.view.updated {plugin, view, tree}`, so it is logged and a reattaching client gets the latest tree from the backlog.
   - **Forwarding:** the daemon also forwards it as the protocol's `view.update` notification.
   - **Failures:** a render error emits `ui.view.failed`.
4. **Commands:**
   - **Flow:** `ui.command {session_id, plugin, command, args}` reaches the plugin's `command`, then the host re-renders right away.
   - **Collection:** `ui@1` is a collection service. Each provider ignores commands addressed to another plugin, so the daemon can try them all.
5. **The typed tree is `pdh_protocol::view::Node`**, parsed leniently:
   - Missing fields take defaults, and table cells may be numbers.
   - An unknown node type becomes `Unsupported {kind}`, which renders as a placeholder rather than failing the tree. A newer plugin degrades gracefully in an older client.
6. **Shared client model** (`pdh_client::view_model`):
   - the list of views;
   - the actions (buttons and form submits) in draw order, so selection means the same thing in every client;
   - stat grouping: consecutive `stat` nodes form one row of tiles; consecutive `button` nodes form one row too.
   - Addendum: a `button` may carry a `tone` (`primary`, `danger`, `quiet`, or empty for the default); older clients ignore it.

   Each client only draws: ratatui in the TUI's Panels tab, GPUI elements in `pdh-gui`.
7. **v1 limits:**
   - `render`'s `state` is `{}`; there is no client-side view state yet.
   - Forms show their fields read-only, and submit their current values.
   - `markdown` renders as wrapped text.
   - `terminal` shows the text it carries; live stream attachment waits for a second producer.

## Consequences

- **`cost-panel`** (WASM) folds `model.response` and `session.turn.finished`, prices tokens from config (Phase 9's model catalog replaces that) and offers a `Reset view` command. Its tree has a golden copy in `fixtures/views/cost-panel.json`.
  - The TUI test renders that golden copy in the Panels tab and presses its button.
  - The GPUI test lays out and paints the same tree.
  - A live run showed both clients rendering the real plugin's output.
- **Instance state:** a UI plugin's state lives in its WASM instance. If a call fails or is cancelled, the instance is discarded (ADR 0005) and the state is lost until the next mount replays the log.

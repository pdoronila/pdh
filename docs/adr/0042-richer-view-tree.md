# 0042. A richer view tree: attributes, typed forms, client actions, layout

- Status: accepted, built 2026-12-09 (phases A, P, B, C)
- Builds on: 0007 (view tree), 0014 (regions, view state, "commands
  describe; clients act"), 0017 (main region), 0033 (scroll regions),
  0035 (gauge), 0038 (global views)
- No kernel change. `PROTOCOL_VERSION` stays 1: every change is additive
  on the wire and old trees parse unchanged.

## Context

Plugin UI is already independent of the toolkit and hot-reloadable. A UI
plugin returns `pdh_protocol::view::Node` JSON, the host
(`crates/pdh-wasm-host/src/ui.rs`) re-renders it debounced and publishes
`ui.view.updated`, and the GUI (`clients/gui/src/panels.rs`) and the TUI
(`clients/tui/src/panels.rs`) draw it through `pdh_client::view_model`.
A plugin built and promoted in Creator mode shows up in a running client
without a rebuild. (This came up while looking at replacing GPUI with
another toolkit: the toolkit is not the limit.)

What limits plugins is what the tree can say. Today it has 17 node kinds
(`panel`, `text`, `markdown`, `stat`, `list`, `table`, `diff`, `terminal`,
`button`, `form`, `timeline`, `entry`, `toolbar`, `badges`, `gauge`,
`scroll`, plus `unsupported`). They are good at read-only dashboards and
weak at:

- **Identity and state.** Nodes have no id. Form inputs are keyed by hand
  (`view/field` in `panels.rs`) and scroll state by `scroll.id`.
- **Input.** A `Field` is `{name, label, value}` strings: one-line text
  only. There is no toggle, select, number, multi-line or secret field, and
  no way to show a field's error.
- **Doing anything but running a command.** A button can only call
  `ui.command`. It can't open a file, switch session, focus a view, open a
  URL, fill the composer or copy text.
- **Layout.** Panels only stack vertically. There are no rows, columns,
  collapsible sections or tabs.
- **Collections.** Table cells are strings. Rows can't be clicked, keyed,
  sorted or paged.
- **Cost.** Every render sends and logs the whole tree.

So screens that need these are still written natively in the GUI:
Settings (`clients/gui/src/settings.rs`, about 1,700 lines) and the spend
chart. Something a Creator plugin can't express can't be hot-reloaded,
and it has to be written twice (GPUI and ratatui).

**The north-star test:** could a Settings section be a plugin view? If it
can, nearly anything a plugin author wants can be.

## Decisions

### 1. Common attributes on every node

Any node may carry:

| Field | Meaning |
| --- | --- |
| `id` | Stable identity within the view. Keys client state (inputs, open `details`, selected `tabs`, scroll), and is the address for patches (decision 7). Unique per view; a duplicate is ignored after its first use. |
| `tone` | `primary`, `ok`, `warn`, `error`, `danger`, `quiet`, the timeline tones, or empty. Nodes that have their own `tone` today keep it; others gain one (text color, panel accent). |
| `tooltip` | Hover text (GUI); the TUI shows it on the status line when the node is selected. |
| `disabled` | The node's actions are drawn but don't fire. Lets plugins show "Merge (checks running)" without removing the button. |
| `confirm` | On anything with an action: the client asks this question first (GUI: a small dialog; TUI: a y/n line). Replaces the two-step "Delete? / Really delete" flows plugins hand-roll. |
| `fallback` | A node, usually simple, that a client draws in place of a kind it doesn't know. Without one, it still draws the `unsupported` placeholder. |

**Rust shape.** `Node` becomes `struct Node { attrs: Attrs, kind: NodeKind }`.
`NodeKind` is today's enum. `Node::parse` reads `attrs` from the same JSON
object, so the wire format is flat (`{"type": "button", "id": "merge",
"confirm": "Merge into main?", …}`). Serialization stays flat too. This is
a Rust API change inside the workspace (view_model, GUI, TUI, the
daemon's native views in `tasks.rs`, `automations/`, `pipeline/`). It is
not a wire change: WASM plugins write JSON by hand (`serde_json::json!`).

**Rejected: per-client capability negotiation.** Views are rendered once
in the daemon and shared by every attached client (ADR 0014's view state
is shared, too), so a plugin can't render differently per client.
`fallback` lets each client choose for itself.

### 2. Typed form fields

`Field` gains:

| Field | Meaning |
| --- | --- |
| `kind` | `text` (default), `multiline`, `number`, `toggle`, `select`, `secret`, `path`. Unknown kinds are `text`. |
| `options` | For `select`: `[{value, label}]`. |
| `placeholder`, `help` | Hint text in the field; a line under it. |
| `required` | Submit is disabled until it has a value. |
| `error` | Shown under the field in the error tone. |

Submit args stay `{name: value}`. Values are strings for `text`,
`multiline`, `select`, `secret` and `path`, a JSON number for `number`
and a bool for `toggle`. Existing forms (all text) submit exactly what
they submit today.

**Errors are rendered, not returned.** A command that rejects input keeps
the errors in the plugin's state and its next render sets `error` on the
fields. That keeps render pure (ADR 0007) and the errors survive a
reattach. Clients keep what the user typed across that redraw (inputs are
keyed by the field's `id`, else by `view/name` as today).

`secret` fields are drawn masked and their values never appear in a
rendered tree: the plugin should store the value (e.g. via the keychain
path Settings uses) and render the field empty with a `placeholder` such
as "saved".

A form may also submit on change: `submit_on: "change"` (default
`"button"`) runs the submit command when a `toggle` or `select` changes,
which is what settings rows want.

### 3. Client actions: `open`

ADR 0014 lets a command plugin ask the client for actions (`{action:
{kind, …}}`). Views get the same: any node that has an action (`button`,
toolbar items, table rows, `entry`) may carry `open` instead of, or as
well as, `command`. When both are present, the command runs first and the
open happens if it succeeds.

| `open.kind` | Fields | GUI | TUI |
| --- | --- | --- | --- |
| `file` | `path`, `line?` | Opens in the user's editor (`open` for now; an editor setting later) | Shows the path; Enter copies it |
| `session` | `id` | Switches to the session | Same |
| `view` | `plugin`, `view` | Focuses that view's tab or page | Same |
| `url` | `url` (http/https only) | System browser | Shows it; Enter copies it |
| `insert` | `text` | Puts the text into the composer | Same |
| `copy` | `text` | Clipboard, with a toast | Same |

Plugins only ask. The client decides, and an unknown kind is ignored. No
new capability is needed, and nothing runs on the daemon. A relative
`path` resolves against the session's workspace.

`button.command` becomes optional (a button with only `open` is a link).

### 4. Layout nodes (phase B)

- `row {children, gap?, align?: start|center|end|between, wrap?}` lays
  children left to right. The TUI stacks them when they don't fit.
- `columns {children, weights?}`: side-by-side columns; `weights` like
  `[2, 1]`. Under a width threshold (GUI ~480px, TUI 80 cols) they stack.
- `details {summary, open?, children}`: a collapsible section. `open` is
  the initial state; afterwards the client keeps it, keyed by `id`.
- `tabs {tabs: [{label, children, badge?}], selected?}`: the client keeps
  the selection, keyed by `id`.

Open sections and selected tabs are client-side state on purpose: they
don't go through `ui.state` (ADR 0014), which is shared by every client
and costs a re-render. A plugin that needs to know (to render lazily)
uses a `command` on the tab as today.

### 5. Collections (phase B)

- **Table rows can be objects:** `{key, cells, command?, args?, open?,
  tone?}`. Array rows still work. A row with an action is clickable (GUI)
  or selectable (TUI, Enter).
- **Typed cells:** a cell may be a node (`badges`, `gauge`, `button`,
  `text` with a tone) instead of a string. Unknown cell nodes fall back to
  their `fallback` or their text.
- **Sorting:** `sortable: true` on the table lets the client sort by any
  column (numbers numerically); client-side, keyed by the table's `id`.
- **Paging:** `{total, more: {command, args}}` on `table`, `list` and
  `scroll`. The client shows "N more" and runs the command; the plugin
  renders more rows. This lets plugins stop sending thousands of rows.
- `entry` gains `actions: [{label, command, args, open, tone, confirm}]`,
  drawn as a ⋯ menu.

### 6. Content nodes (phase C)

- `code {lang, text, path?, start_line?}`: syntax highlighting (there is
  no highlighter in the clients yet: the GUI's markdown only styles inline
  spans, so this picks one, e.g. syntect, and markdown code blocks get it
  too); clicking a line with a `path` is an `open {kind: file}`.
- `diff` gains `path?` and `hunk_actions: [{label, command}]`. Each hunk
  can be accepted or reverted; the command receives `{path, hunk}` (its
  index and header).
- `chart {kind: bar|line|sparkline, series: [{label, tone, points:
  [[x, y]]}], x_label?, y_label?, stacked?}`. Enough to move the spend
  chart out of the GUI. The TUI draws bars and sparklines with block
  characters.
- `icon {name}` from a fixed, documented set, usable on its own or as
  `icon` on `button`, `entry`, `stat` and tab labels. No images yet: they
  raise size and sandbox questions (a plugin naming arbitrary files).

### 7. Patches instead of whole trees (phase C)

Today every render emits the whole tree as `ui.view.updated`, so every
update is logged and sent in full. With ids (decision 1), the host can
diff the new tree against the last one and send:

`ui.view.patched {plugin, view, base, ops: [{op: replace|append|remove,
id, node?}]}`

- `base` is the seq of the full tree the patch applies to. The host emits
  a full `ui.view.updated` at mount, on reattach (backfill), every N
  patches or when the patch would be bigger than the tree.
- Compact backfill (`server/backfill.rs`, ADR 0036) folds patches into a
  single latest tree, so readers see no difference.
- Clients that miss a base, or see a patch they can't apply, ask for a
  fresh tree (`ui.state` with the current state re-renders).
- A plugin doesn't change: it still returns whole trees. The diff is the
  host's job.

### 8. A gallery plugin and documentation

- `plugins/ui-gallery` (WASM, region `main`) renders every node kind and
  attribute, including the fallbacks. Its tree is the golden fixture
  `fixtures/views/gallery.json`, drawn by the GUI and TUI tests, like
  `cost-panel.json` (ADR 0007).
- `skills/pdh-plugin-authoring/SKILL.src.md` documents each node, then
  `cargo pdh gen-skill`. Creator sessions learn the new nodes from there.

### 9. A `settings` region (phase B)

`[ui.views.<id>] region = "settings"` puts a view on the Settings page as
a section (title from the manifest). The global host mounts these, so
they work with no session open (ADR 0038). This is the north-star test.

### 10. Previews: an agent can see what its plugin draws

Rune advertises headless rendering (render a PNG, dump the element tree,
script input). An agent building a UI plugin in Creator mode wants the
same: today it can trial a plugin's logic (`plugin_trial`) but never sees
the view it renders. PDH can do this without changing toolkits, and
mostly without GPUI's help.

**What GPUI offers (checked against the `gpui` 0.2.2 source):** no
render-to-image. Its `screen-capture` feature is screen sharing (`scap`),
and the `test-support` platform lays out and paints without producing
pixels. An offscreen render-to-texture would need a change to GPUI's Metal
renderer (a fork or an upstream patch). This ADR does not take that on.
Instead it gives previews in three layers, cheapest first:

1. **The tree, checked.** `ui.preview {plugin, view, events?, state?,
   width?}` renders a view and returns the tree plus problems a linter
   finds: unknown kinds without a `fallback`, duplicate `id`s, buttons
   with neither `command` nor `open`, `select`s without `options`, empty
   `form`s, trees over the size cap. Runs in the daemon, on any platform.
2. **A text render.** The same call returns the TUI's drawing of the view
   at `width` columns (ratatui's `TestBackend`, which the TUI tests use
   already) as plain text. It works on Linux and in CI, and models read it
   well. It shows layout problems (stacking, truncation, wrapped tables).
   The TUI renderer moves into a library target so the daemon can call it.
3. **Pixels, from the GUI (macOS).** When a GUI is attached, the daemon
   asks it with a client request `ui.capture {plugin, view, width, height,
   theme}`. The GUI draws the view in a borderless window of that size off
   to the side, captures its own window (ScreenCaptureKit's
   `SCScreenshotManager` with a filter for that one window; the window
   comes from `raw_window_handle`, which GPUI's `Window` implements), puts
   the PNG in the blob store and answers with its reference. No GUI
   attached, or capture refused: the call returns layers 1 and 2 and says
   why there is no image.

**The tool.** Creator gets `plugin_preview {build_id, view, events?,
state?, width?, image?}`. It mounts the build as `plugin_trial` does,
replays `events` (or a fixture) into it, renders, and returns the three
layers. The image goes back to the model as an image part after the tool
result, which `model-anthropic` already supports for screenshot tools.
`plugin_preview` is read-only and allowed wherever `plugin_trial` is.
`ui.preview` is also on `pdh` as `pdh ui preview <plugin> <view>
[--events <file>] [--width N] [--png out.png]`.

The gallery (decision 8) is the test bed: its golden PNG per theme on
macOS and its golden text render everywhere.

**Scripted input.** A preview can drive the view before it is captured,
as Rune's headless mode does. `ui.preview` and `plugin_preview` take
`steps`, run in order, each addressing a node by its `id` (decision 1):

| Step | Effect |
| --- | --- |
| `{click: id}` | Fires the node's action (`button`, toolbar item, table row, `entry`). |
| `{type: {id, text}}` | Sets a form field's value. |
| `{toggle: id}`, `{select: {id, value}}` | Sets a toggle or select field (and submits, with `submit_on: "change"`). |
| `{submit: id}` | Submits a form with the values set so far. |
| `{expand: id}`, `{tab: {id, index}}` | Opens a `details` or picks a tab (phase B). |
| `{event: {topic, payload}}` | Feeds an event into the plugin, as if it came from the bus. |
| `{capture: label}` | Records the view at this point. |

- **Where steps run.** Layers 1 and 2 run them in the daemon against the
  trial instance: a click or submit calls the plugin's `command` with the
  node's args, then the view is rendered again. Client-side state
  (`details`, tabs, typed but unsubmitted values) is simulated by the
  preview itself. Layer 3 sends the same steps to the GUI with
  `ui.capture`, which performs them through its real input handling, so
  client behaviour (`confirm`, focus, keyed input state) is exercised too.
- **What comes back.** A result per `capture` step, and one at the end:
  the tree, lint problems, the text render and, with a GUI, a PNG. Each
  step also reports what happened: the command it ran and its result or
  error, or a step that matched no node (a lint problem, not a failure of
  the call).
- **Side effects stay inside the trial.** `open` actions are recorded
  ("would open file src/lib.rs:12"), not performed. `confirm` prompts are
  answered yes and noted. Commands run in the trial instance with the
  trial's capability ceiling (ADR 0009), so a preview can't touch the
  user's real sessions or files beyond what `plugin_trial` already can.
- **Steps double as tests.** `plugin_trial`'s tests may include preview
  steps with an expected tree fragment or text render, so a UI plugin's
  behaviour is checked before a promote, not only its logic.

**The fallback for pixels: GPUI renders to a texture.** Layer 3's window
capture may turn out fragile: a Screen Recording prompt, windows placed
off-screen that macOS doesn't composite, capture timing, or CI machines
without a logged-in session. If so, the GUI renders the preview window
into a texture instead of the screen: GPUI's Metal renderer gets an
offscreen target (an `MTLTexture` it draws to and reads back, or
`framebufferOnly = false` on its `CAMetalLayer` and a read of the last
drawable). That needs no permission and no visible window, and works in
the GPUI test harness, so previews become truly headless on macOS. It is
a change to GPUI, so PDH carries it as a small patch on the pinned 0.2.2
(`[patch.crates-io]` to a fork with that one change) and proposes it
upstream. That is a deliberate exception to ADR 0008's "published crates
only", made only if capture proves fragile, and dropped once upstream
GPUI has it.

## Phases

Every phase adds the protocol pieces, the view_model, GUI and TUI drawing,
tests on all three, the gallery and the skill. Each needs a changeset:
`workspace: minor` (and `plugins-workspace` if pdh-guest gains helpers).
The new gallery plugin is new code and needs no bump of its own.

### Phase A: attributes, typed forms, actions, gallery

1. `Attrs` and `Node {attrs, kind}`; lenient parse of `id`, `tone`,
   `tooltip`, `disabled`, `confirm`, `fallback` on every node; flat
   serialize. Migrate the workspace's uses of `Node`.
2. Typed `Field` (`kind`, `options`, `placeholder`, `help`, `required`,
   `error`, `id`), typed submit values, `submit_on`.
3. `open` on buttons, toolbar items and entries; optional
   `button.command`; client handling of the six kinds; `confirm`.
4. `plugins/ui-gallery` and `fixtures/views/gallery.json`; skill update.

**Done when:**
- `view::tests` round-trip every attribute and field kind, and parse an
  unknown kind with and without a `fallback`;
- the view_model test checks that a `disabled` button is not an action and
  that `open` actions come out in draw order;
- the GUI tests (gpui test harness) draw the gallery, fire a `confirm`ed
  button only after confirming, submit a form with a toggle and a select
  and get typed args, and keep a typed value across a redraw that adds an
  `error`;
- the TUI test draws the gallery and runs a `copy` and an `insert` action;
- the existing golden trees (`cost-panel`, `todos`, `trajectory`) still
  draw unchanged;
- `cargo pdh gen-skill --check` passes.

### Phase B: layout, collections, the settings region

1. `row`, `columns`, `details`, `tabs`, with client-side state keyed by
   `id`; the GUI keeps it in the gui-handoff like scroll state (ADR 0033).
2. Object table rows, typed cells, `sortable`, paging (`total`, `more`),
   `entry.actions`.
3. Region `settings`. Move one Settings section into a plugin view and
   delete its native code. The proposed first one is Settings → Skills
   (the `[skills] allow` list: one toggle per skill, `submit_on:
   "change"`).
4. The daemon's native views adopt what fits: the Tasks page's suggested
   cards use `details` and `entry.actions`; pipeline stages use `open
   {kind: session}`.

**Done when:** gallery tests cover each node, including narrow-width
stacking in both clients and sort and paging in the GUI; the Skills
section works from a plugin in both clients with no native Settings code
left for it; a handoff test keeps an open `details` and a selected tab.

### Phase P: previews (can start beside phase A)

1. `ui.preview` in the daemon: render with optional events and state, the
   tree linter, the text render (TUI renderer as a library).
2. `plugin_preview` in Creator; `pdh ui preview`; the plugin-authoring
   skill tells Creator agents to preview before promoting a UI plugin.
3. GUI `ui.capture`: offscreen-positioned window, own-window capture, PNG
   to the blob store; the client request in the protocol (additive).
4. Scripted input: `steps` in the daemon (layers 1 and 2) and in the
   GUI's `ui.capture` (layer 3); per-step results; preview steps in
   `plugin_trial` tests.
5. Only if step 3 proves fragile: GPUI render-to-texture as a patched
   0.2.2, used by `ui.capture` in place of window capture; proposed
   upstream.

**Done when:**
- a daemon test previews the gallery and a deliberately broken tree and
  gets the expected lint problems and a text render matching a golden
  file;
- a Creator test builds a small UI plugin, previews it, and the result
  carries the tree and the text render (and an image part when a fake
  client answers `ui.capture`);
- a GUI test (macOS, ignored in Linux CI) captures the gallery and checks
  the PNG's size and that it is not blank;
- with no GUI attached, `plugin_preview` says so and still returns layers
  1 and 2;
- a daemon test scripts the gallery (type into a field, toggle, submit,
  click a `confirm`ed button, click an `open` button) and checks each
  capture's tree and text render, that the `open` was recorded and not
  performed, and that a step naming a missing `id` is reported;
- a Creator test promotes a UI plugin only after its preview-step tests
  pass, and a broken one is refused with the failing step named;
- the GUI test runs the same steps through `ui.capture` and gets a PNG per
  capture.
- (step 5, if done) the gallery capture works in the GPUI test harness
  with no window on screen and no Screen Recording permission.

### Phase C: content nodes and patches

1. `code`, `diff` with `path` and hunk actions, `chart`, `icon`.
2. Move the spend chart to a plugin view (region `status` or `settings`),
   leaving the header chip native if that's simpler.
3. Host-side diff and `ui.view.patched`; compact backfill folding; the
   client re-sync path.

**Done when:** gallery tests cover the content nodes; a test renders the
trajectory view across 500 steps and the logged bytes with patches are
well under (target: a fifth of) the bytes of full trees; a backfill
test folds patches into the same tree a full render gives; a client that
drops a patch recovers a correct tree.

## As built

Phases A, P, B and C are in (commits "ADR 0042 phase A/P/B/C"). Where
the build went another way than the text above:

- **Disabled actions** stay in `view_model::actions` (flagged), so action
  numbers don't shift when a button greys out; clients refuse to run them.
- **Previews** are a library and a CLI, not a daemon request:
  `pdh_client::preview` (lint, text render via `pdh_client::view_text`,
  steps), used by Creator's `plugin_preview`, `plugin_trial`'s
  `{preview: {steps, expect_contains}}` and `pdh ui preview <dir>
  [--steps f] [--png out.png]`. Layer 3 goes through the daemon's capture
  hub (`pdh_daemon::capture`: a client says `ui.capture.serve`, a preview
  sends `ui.capture` and waits for `ui.capture.done`).
- **The GUI's capture** (`clients/gui/src/capture.rs`): the GUI says
  `ui.capture.serve` when it connects; each `ui.capture` opens a small
  borderless window (a non-activating panel near the top-left of the
  screen, title-bar buttons hidden) that draws the request's tree with
  the GUI's own renderer, waits 400 ms, takes the window's image with
  `CGWindowListCreateImage` for that one window (an app's own windows
  need no Screen Recording permission; through objc2's safe bindings, so
  no `unsafe`), closes it and answers `ui.capture.done {png, width,
  height, steps}`. The image is as tall as the view draws (up to the
  request's `height`, 4000 points from previews): a 900-point window is
  captured a slice at a time, the content scrolled between slices, and
  the slices stitched and cut to the content (a titled window can't be
  taller than the screen); see-through pixels (the window's rounded
  corners) are laid on the background. Requests queue and run one at a
  time. The window shows
  for about half a second rather than off-screen, and the tree drawn is
  the one after the steps (the daemon runs them), so steps aren't
  replayed as clicks. The GUI test drives the queue, the window and the
  answer with a stand-in image; the real capture is checked by hand on
  a Mac (`pdh gui`, then `pdh ui preview <dir> --png out.png`).
  `CGWindowListCreateImage` is deprecated: if a later macOS refuses it,
  ScreenCaptureKit (with the permission) or GPUI render-to-texture
  (Phase P step 5) takes its place.
- **Region `settings`** holds Settings → Skills (`pdh.settings.skills`,
  `crates/pdh-daemon/src/settings_views.rs`) and Spend (`pdh.spend`,
  `crates/pdh-daemon/src/spend_view.rs`), both native plugins of the
  global host (ADR 0038). The spend popup draws the same view; the
  header chip stays native. The TUI's `/settings` opens the global host's
  views in the Panels tab, where ←/→ pick a field and Space switches a
  toggle (and submits a `submit_on: change` form).
- **Native views** (tasks, pipeline, automations) use `open {kind:
  session}`; suggested todo cards fold context and prompt into `details`.
  The session links stay buttons, not `entry.actions`.
- **Content nodes:** `icon` is an attribute on every node and on tabs as
  well as a node of its own. Code is highlighted by a small built-in
  tokenizer (`pdh_client::highlight`), not syntect. Hunk actions get args
  `{path, hunk, header}`.
- **Patches:** the host keeps whole trees from plugins and diffs them
  (`pdh_protocol::view_patch`). Ops address nodes by `id`: `replace`,
  `append`, `remove`, plus `set` and `splice` inside a node's JSON when
  that is smaller than a replace (so a timeline that grows a row doesn't
  resend itself). `base` is the seq of the previous view event for that
  view (patches chain), not of the last whole tree. Trees under 4 KB are
  always sent whole; a patch over half the tree, or the 50th in a row,
  goes whole. A client that sees a `base` it doesn't have marks the view
  stale and calls `ui.resync {plugin, view}` (a new method rather than
  `ui.state`), which sends it whole again. The compact backfill folds
  patches into one `ui.view.updated`. Native (daemon) views send whole
  trees only. Over 500 trajectory steps (the plugin now gives its parts
  and rows ids) the logged bytes are about 3% of whole trees.

## Consequences

- Plugins can build config screens, navigable reports and actionable
  lists, all hot-reloadable and drawn by both clients.
- The GUI and TUI each grow a renderer per node, so every new kind costs
  two implementations and tests. That's the trade the view tree already
  made (ADR 0007/0008); the gallery keeps it honest.
- `open` gives plugins a way to move the user around. It is limited to
  the listed kinds, and every one is something the user could do by hand.
- Moving Settings sections into plugins puts them through the plugin
  lifecycle: a failing plugin shows `ui.view.failed` instead of a section.
  The Settings page keeps native code for what must always work
  (providers and keys, plugins on/off, daemon light).

## Open questions

- `open {kind: file}`: which editor? A Settings field (`editor`, e.g.
  `zed`, `code -g {path}:{line}`), or a native in-app viewer later.
- Should client-side state (open `details`, tabs, sort) also go in
  gui.json, not just the handoff?
- A size cap on a rendered tree (and on cells).
- Whether pdh-guest should get a small typed builder for trees, so WASM
  plugins don't hand-write JSON.
- Capturing the GUI's own window: does ScreenCaptureKit need the Screen
  Recording permission for an app's own window? If it does, the first
  capture prompts once and the GUI should explain why, or that alone is a
  reason to go straight to render-to-texture (Phase P step 5).
- Keyboard steps (`{key: "cmd-enter"}`) for layer 3, and whether layers 1
  and 2 should model focus at all.

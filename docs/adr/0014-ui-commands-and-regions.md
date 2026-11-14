# 0014: Composer commands as plugins, panel regions and view state

Status: accepted (GUI milestone 2, 2026-11-14)

## Context

The native client became the daily driver (milestone 1: new sessions, a real editor, markdown, pickers). Chat apps it is compared with (Orca, Claude desktop, Hermes) all have slash commands, `@` file mentions and panels placed around the conversation.

Before this change:
- the TUI hard-coded four slash commands (`/agent`, `/agents`, `/model`, `/models`), and the GUI had none;
- every UI plugin view was drawn in one column, in key order;
- `render`'s `state` argument was always `{}` (ADR 0007, limit 7).

PDH's rule is that behavior lives in plugins and clients only draw. So commands, completions and placement must come from plugins, without kernel changes.

## Decisions

1. **A `command-plugin` world** (`pdh:core/commands`):
   - `available() -> json`: `[{name, aliases, summary, args, category}]`;
   - `run(name, args, context) -> result<json, string>`;
   - `complete(prefix, query) -> json`: `[{label, detail, insert}]`.

   `available` and `run` are async, so a command can call services (`skill@1`). The service is `command@1`, a collection: each provider answers only for itself, the way `ui@1.command` does.
2. **Commands describe; clients act.** `run` returns one of:
   - `{submit: text}`: send it as a message;
   - `{insert: text}`: put it in the composer;
   - `{note: markdown}`: show it;
   - `{action: {kind, ...}}`, with kinds `new`, `fork`, `rename`, `agent`, `model`, `cancel`, `copy`, `clear` and `panel`.

   A command can therefore only ask for what a person could do in the client. Anything that follows goes through the protocol, policy and the log like any other request. A command plugin has no special powers, and Creator can build one.
3. **Protocol** (additive; `PROTOCOL_VERSION` stays 1):
   - `command.list {session_id}`;
   - `command.run {session_id, name, args, context}`: `context` is what the client knows (turns, last answer, agent, model), and the daemon adds the workspace;
   - `command.complete {session_id, prefix, query}`.

   `command.run` resolves aliases and a leading `/`, then calls the plugin that offers the command.
4. **`plugins/commands-core`** (WASM) is the built-in set:
   - session commands: `/new`, `/title`, `/fork`, `/retry`, `/undo`, `/rewind`, `/agent`, `/model`, `/stop`, `/copy`, `/clear`, `/panels`;
   - prompt shortcuts: `/plan`, `/review`, `/diff`, `/init`;
   - every skill as `/<skill>`, plus `/help`;
   - `@file` completion.

   It reads the workspace (`workspace:ro`) to complete file names: it walks the tree with a bound, skips build and VCS directories, and ranks name prefix above name substring, path substring and in-order letters. `/retry`, `/undo` and `/rewind` are `session.fork` at the right turn, plus resend or prefill.
5. **Clients:**
   - **GUI:** typing `/` lists the session's commands and `@` asks for completions. Up/Down choose, Tab or Enter accept, Esc closes. Enter on `/name args` runs the command; `//` sends a literal slash.
   - **TUI:** keeps its built-in `/agent` and `/model` (they work without a command plugin). Every other `/name` goes through `command.run`, so both clients have the same commands.
6. **Panel regions come from the manifest**, with no WIT change:
   ```toml
   [ui.views.cost]
   region = "right"   # right (default) | bottom | status
   title = "Cost"
   ```
   The host adds `region` and `title` to every `ui.view.updated`. Clients place views accordingly:
   - `right`: tabs in the side panel;
   - `bottom`: tabs under the transcript;
   - `status`: compact items in the header.

   Unknown or missing regions go on the right, so older plugins and newer regions degrade gracefully.
7. **View state:** `ui.state {session_id, plugin, view, state}` stores a view's state in the plugin's host adapter and re-renders with it. This is the `state` argument `render` always had, and it supersedes ADR 0007's limit 7. The state is shared by the session's clients, not kept per client, and it lives with the instance like other UI plugin state.

## Consequences

- Adding a command, a completion source or a panel is writing a WASM plugin:
  - `cargo pdh new-plugin <name> --world command-plugin` has a template (CI builds it);
  - the plugin-authoring skill documents the world;
  - Creator trials a command plugin by listing its commands.
- The kernel is unchanged. The daemon gains three command methods and `ui.state`; the WASM host gains one adapter and a manifest section.
- `commands-core` is in the `coding`, `minimal`, `creator` and `commandcode` profiles. It is not in `mock`, whose sessions are the eval baseline and golden recordings.
- **Not done:**
  - per-client view state;
  - completions for triggers other than `@`;
  - commands that stream progress;
  - a command palette (Cmd-K) over commands and sessions.

# 0045. One client logic, two renderers

- Status: accepted, 2026-12-12; phases 1 to 4 built
- Builds on: 0007 (view tree), 0014 ("commands describe; clients act"),
  0019 (mode and submit as one step), 0038 (global views), 0040 (read
  before attach), 0042 (richer view tree), 0044 (TUI panes)
- Amends: 0042's consequence that the Settings page keeps native code for
  providers, keys and plugin switches (decision 4)
- No kernel change. `PROTOCOL_VERSION` stays 1.

## Context

PDH has two clients, the GUI (`clients/gui`, GPUI) and the TUI
(`clients/tui`, ratatui, also as Rex panes). A feature often lands in one
and reaches the other later, differently, or not at all.

Three layers are shared already:

- **Views.** Tasks, Pipelines, Automations, Spend, Settings → Skills,
  Todos, Context and every UI plugin send a `view::Node` tree. Both
  clients draw all its node kinds (`clients/gui/src/panels.rs`,
  `pdh_client::view_text`).
- **The transcript fold** (`pdh_client::Transcript`).
- **List helpers** (`pdh_client::{sessions, agents, view_model}`).

Two are not: the panels each client builds by hand (the rest of Settings,
the daemon's details, the archive, new session), and the **client's
behaviour**: submitting, attaching, approvals, modes, slash commands,
reconnecting. The behaviour is written twice, as `Root` + `bridge.rs`
(`Cmd`, `Update`) in the GUI and `App` + `main.rs` (`Action`, `Outcome`) in
the TUI. What that has cost, read from the code on 2026-12-12:

| | GUI | TUI |
|---|---|---|
| Approving a plan | `session.mode_submit`, one step (ADR 0019) | `session.configure`, its result ignored, then `turn.submit`: a failed mode change still sends the plan |
| `/new`, `/clear` | keeps the agent, title, codemax and code mode | drops them |
| Messages typed while a session opens | held, but steer/queue is lost | held with steer/queue, sent as one ordered batch, kept across a reconnect |
| An unknown command action | a note that says what to do | a status line |
| Workspaces, deleting a session, keys, budgets, picked models | yes | no |
| Searching sessions; loading, unloading and configuring plugins | no | yes |
| Daemon health rules | `Root::health` | a copy in `native.rs` |

Neither client is the better one throughout, so "port the GUI to the TUI"
is not the answer.

## Decisions

### 1. Three layers, and one place for each kind of change

| Layer | Where | Holds |
|---|---|---|
| **Views** | the daemon's native views and UI plugins | what a panel shows and what its buttons do |
| **Controller** | `pdh_client::app` (new) | client state, and what every action does |
| **Renderers** | `clients/gui`, `clients/tui` | drawing, and turning keys and clicks into intents |

A new feature goes to the highest layer that can hold it:

1. A panel, page, list, form or Settings section is a **view tree**. It
   needs no client code.
2. An action or client state that isn't a panel (a composer command, a
   session switch, a chip) is an **intent** in the controller, with its
   tests there. Each client adds a key or a button, and draws the state.
3. Only what depends on the toolkit goes in a **client** (decision 5).

A view that needs something the tree can't say gets a new node kind or
attribute, in both renderers and the gallery in one change (ADR 0042), not
a native panel in one client.

### 2. The controller does no I/O

`pdh_client::app` is a state machine both clients drive:

```rust
pub struct Controller { /* sessions, transcripts, settings, held messages, … */ }

impl Controller {
    /// The user did something.
    pub fn intent(&mut self, intent: Intent, now: &Now) -> Vec<Effect>;
    /// The daemon answered, sent an event, connected or went away.
    pub fn update(&mut self, update: Update, now: &Now) -> Vec<Effect>;
}

/// What the client still owns and the controller reads: the session on
/// screen, the list, the composer's text. It shrinks with each phase.
pub struct Now<'a> { /* … */ }

pub enum Effect {
    /// A daemon request, for the shared runner.
    Daemon(Request),
    /// Something only the client can do.
    Shell(Shell),
}
```

- **`Intent`** names what the user meant (`Submit {text, images, when}`,
  `Approve`, `CycleMode`, `NewSession`, `SwitchTo`, `CommandResult`), never
  a key or a click.
- **`Shell`** is the short list of things a toolkit does: set the
  composer's text, copy, open a file or URL, notify, focus a panel, open a
  picker, ask to confirm.
- **Time is an input** (`Now::at`), so backoff can be tested without a
  clock.
- It depends on neither GPUI nor ratatui, and not on the `text` feature.
- **Composer text stays in each client's input widget.** An intent carries
  it, and `Shell::SetComposer` changes it. Cursor, selection, IME and
  history keys differ too much to share.

Rejected: sharing helper functions and leaving the flow in each client.
That is today's arrangement; the flow is the part that diverged.

### 3. One runner talks to the daemon

`Request::run(client, conn)` carries out an `Effect::Daemon` and answers
with `Update`s. It replaces the same calls in `bridge::perform` and the
TUI's `perform`, and says which requests the next one must wait for
(`in_order`), since a plan must not overtake its mode change.

Each client keeps the loop around it, because that is where they differ:
the GUI its runtime thread, channels and pollers (ADR 0008), the TUI its
main loop. They connect, hand on `Connected` and `Disconnected`, and give
each connection its number.

### 4. Panels move to view trees, one section at a time

Like Settings → Skills (ADR 0042), each remaining hand-built panel becomes
a native view of the global host, and the code for it in both clients goes
in the same change: General, Budgets, Models and Codemax, Plugins and
Patches, Agent CLIs, the daemon's details, the Archive, and last
Providers & keys.

- **Keys don't go through a view's command.** A `secret` field's value
  would pass through the plugin that owns the view. Key fields keep
  `settings.credential`, which goes straight to the keychain. How a form
  names that route is settled in that phase; until then keys stay native.
- **A way back when views fail.** ADR 0042 kept providers and plugin
  switches native because a failing plugin shows `ui.view.failed`. These
  views are native plugins compiled into the daemon, not WASM, which
  lowers that risk but doesn't remove it. So `pdh auth`, settings.toml and
  `pdh --safe` must be able to undo anything these pages do before the
  native page is deleted, and the error state must name them.
- **The connection light stays native.** It has to work when the daemon
  doesn't. Its rules move to the controller.

### 5. What stays per client, on purpose

- **Drawing the chat.** Streaming, scroll anchoring and text selection are
  where each toolkit earns its place. The state it draws is shared.
- Text input, terminal drawing, animation, themes.
- **GUI:** windows, the restart handoff, `ui.capture`, drag and drop.
- **TUI:** Rex panes, OSC 7501/7577, key-only navigation.
- **Layout.** The same features, not the same screen: a GUI popover may be
  a TUI pane.

### 6. Drift fails a check instead of being noticed later

- **Compile time:** clients match `Shell` with no `_` arm, so a new effect
  doesn't build until both clients handle it.
- **No direct daemon calls:** a test scans `clients/*/src` for request
  types and compares with a list of those not moved yet. The
  list may only shrink. It is empty when phase 4 is done, apart from
  named exceptions such as `ui.capture.done`.
- **Both clients offer every intent:** a test checks that each client's
  sources use every `Intent`, or that it is on a short list with the reason
  it doesn't apply.
- **Tests move up.** Behaviour is tested once, on the controller; client
  tests cover drawing and input.

### 7. Agents are told in CLAUDE.md, not in a new skill

The rule of decision 1 is a short entry under CLAUDE.md's Rules. It is
read in every session, by Claude Code, by PDH's own agents (the
project-rules prompt section) and by the factory's reviewer, which checks
changes against the repo's rules. A skill loads only when an agent thinks
to load it, and an agent about to add a native panel is one that hasn't.
`skills/pdh-self-hosting` points to the rule in its section on client
changes; `skills/pdh-plugin-authoring` already documents the view tree.

## Phases

Each ships on its own, with a changeset, and leaves both clients working.
Until the last one, a client's own state and the controller sit side by
side; a piece of state has one owner at any time.

1. **Command results, mode and submit.** `pdh_client::app` with `Intent`,
   `Effect` and `Shell`; `command_result`, `/new`, configure and
   `session.mode_submit` in it. Each client carries out the effects with
   the code it has. *Done when* one test suite covers command results, a
   failed mode change sends nothing in either client and keeps the text,
   and `/new` keeps the agent, codemax and code mode in both.
2. **The runner, attach, held messages, reconnect.** Starts from the TUI's
   batches and their tests, plus the GUI's read-ahead and snapshots
   (ADR 0040). The riskiest phase: a mistake loses or repeats a message.
   *Done when* the TUI's held-batch tests pass on the controller, a
   property test finds no lost, reordered or knowingly repeated message
   across random disconnects, and `bridge::perform` and the TUI's
   `perform` are gone for these calls.
3. **Sessions and workspaces.** The list, grouping, activity, approvals,
   new session, archive, delete, search, and the health rules. *Done when*
   the TUI can manage workspaces and delete a session, and the GUI can
   search.
4. **Panels to view trees** (decision 4), one section per change. *Done
   when* `clients/gui/src/settings.rs` and `settings_rows` in
   `clients/tui/src/native.rs` hold no section but what decision 4 keeps
   native.

## As built

**Phase 1** (`crates/pdh-client/src/app/`):

- `Controller` holds each session's agent, model and settings, the fork a
  command asked for, and a mode-then-send on its way. `Now` carries the
  rest. `Intent` has the three switches both clients offer (mode, codemax,
  code mode); command results are an `Update`, since the daemon sends them.
- `Change` (default mode, configure, mode-then-send) runs in `pdh-client`
  already (`Change::run`), ahead of phase 2's runner: the fallback for
  older daemons and the words for a failure belong to it. The clients carry
  out the other requests with their own code.
- **The text of a mode-then-send displaces the composer's draft** until the
  daemon answers (ADR 0019). The draft now comes back when it is taken, and
  goes under the text when it is refused. Before, the GUI lost it.
- A connection lost before the answer says the text may have been sent,
  not that nothing was.
- `/mode` without a mode does in the TUI what the chip does in the GUI: ask
  and auto are for every session (ADR 0027).
- A failed fork hands its message to an empty composer. In the TUI it
  stayed behind and went to the next session created.
- A command's message no longer passes through the composer, so it doesn't
  replace what is typed there.

**Phase 2** (`app/links.rs`, `app/request.rs`):

- `Controller` holds the transcripts too, which sessions are open on this
  connection, and an outbox. `Controller::open_live` takes each session
  list; `Intent::Open` and `Intent::Submit` are the rest.
- **One message per session is in flight**, instead of the TUI's batches.
  Nothing has to be taken back from a batch a reconnect cut short: a
  message whose connection went keeps its place until its call answers, and
  the next one waits. Batch ids, orphaned batches and re-holding are gone.
- **What an answer means:** taken; refused (nothing arrived: back to the
  composer, or held in its place for a session not on screen); unanswered
  (it may have arrived: never sent again by itself, shown to the person);
  never left (sent again).
- **`when` is always sent.** Both clients left it out when no turn seemed
  to run, and the daemon then refuses a message if one does. Two messages
  typed while a session opened met this: the first started a turn and the
  second was refused.
- **A call on a dead connection answers.** `Client::call` could wait
  forever when the connection went just before it.
- A message for a session that isn't open opens it, a stopped one too. One
  typed while the daemon is down goes out when it is back.
- **Both clients now do what one did:** wait 5 to 60 s before opening a
  session again that failed (the GUI waited for a click); open background
  sessions four at a time (the GUI all at once, the TUI one by one); read a
  session's settings after attaching; give a fork the profile's env (the
  TUI gave none). Reading recent sessions ahead stays the GUI's choice
  (`set_read_ahead`).
- `no_message_is_lost_repeated_or_reordered` plays random typing, refusals,
  dropped connections, late answers and session switches against the
  controller. It was checked by breaking the code three ways. The TUI's
  batch tests went with the batches; `app/links_tests.rs` covers the same
  cases.
- **Checked live** (TUI, a scratch home, the mock model): 21 messages typed
  while the daemon was killed three times arrived once each, in order.

**Phase 3** (`app/lists.rs`, `health.rs`, `sessions::rows`):

- `Controller` holds the sessions, the workspaces, unread marks, the
  archive, the last search and approvals put off. `Now` is down to the
  session on screen, the composer's text and the time.
- **`sessions::rows` is the session list both clients draw:** Main, each
  workspace with its sessions, their unfolded subagents. What is folded
  stays the client's (the GUI saves it). So the TUI now groups by workspace
  and folds subagents too; Space unfolds.
- **Archiving and deleting** take a session and its subagents off the list
  at once, and hide them until the daemon answered, so a list asked for
  earlier doesn't bring them back. `Shell::Gone` says which went and what
  to open instead: a live session before a stopped one. Without a daemon
  nothing leaves the list. Main can be neither archived nor deleted here;
  the daemon would delete it.
- **Asking first is the client's** (the GUI's second click, the TUI's y/n):
  the controller carries out what it is told.
- **An archived session is read in both clients**, never attached, takes
  no messages, and goes on from where it was read once restored.
- **Search** covers titles, folders and what was said, archived sessions
  too, one row per session. Words the index would read as syntax
  (`foo-bar`) are quoted; before, they failed and found nothing.
- **A search doesn't wait for the index** (`server/search.rs`). The first
  search of a home found no session indexed: with 379 of them it seemed
  stuck, and each Enter started the whole job again beside the others. Now
  it answers from the indexes that are up to date, one worker builds the
  rest, newest first, `session.search_pending` says how many are left, and
  the controller repeats the search until there are none, adding what turns
  up below. The index leaves out what other events repeat (streamed chunks,
  the conversation resent with each request, views), which makes it seven
  times quicker to build and a third of the size.
- **Workspaces** are read on connecting, every 30 s, and when a session
  shows up in a folder no workspace covers. That was the GUI's poller.
- `Request::run` answers with the session list ahead of what changed it, so
  a new session is in the list before it is shown.
- The TUI gained workspaces (w add, r rename, d remove), deleting (d),
  archiving (a) and renaming from the list, and reading archived sessions.
  The GUI gained search (Cmd-F, ⌕). It offers no Stop, on purpose.
- The two drift tests of decision 6 are `crates/pdh-client/tests/drift.rs`.
- Settings, models, agents, commands and terminals still call the daemon
  from the clients: 28 request types in the GUI, 18 in the TUI.

**Phase 4** (`crates/pdh-daemon/src/settings_views/`,
`crates/pdh-client/src/settings.rs`):

- `pdh.settings`, one native plugin of the global host, draws General,
  Agent CLIs, Models, Codemax, Plugins (and patches) and Budgets. Each view
  is a function of the `settings.get` page. Each command becomes the change
  the protocol's `settings.*` call makes, through the same code
  (`SettingsHost`), so what a switch does is in one place.
- **A form sends all it holds; only what differs is saved.** Otherwise
  changing the profile would set every session's mode again.
- The views are drawn again when settings.toml changes, whoever changed it.
  What isn't in that file (the CLIs, codemax's handbacks, a provider's
  models) is read when a client opens Settings (its `refresh` command) or a
  button asks.
- **Drawing never reads a key.** The global host starts with the daemon,
  and on macOS a key another build saved can make the keychain ask the
  person, so the page would wait for an answer with nobody there. These
  views count a key as saved by its name in the home's index, the env, or
  the look described below.
- `pdh_client::settings` has the sections, their order and the words for
  when the views don't work (settings.toml, `pdh auth`, `pdh --safe`).
- **Forms in the TUI can be filled in** (it could only switch and pick):
  ↑↓ walk the fields, Enter types, and a panel scrolls to what is selected.
  In the GUI a field takes the value its view draws when that changes, and
  keeps what is typed otherwise.
- **`open: {kind: "login", id}`** runs an agent CLI's own sign-in. A view
  names the CLI, never a command, so a plugin can't put one in a terminal.
- Moved on the way: ticking a provider's models from its key card to
  Models, web search's switch to General, and what only a GUI window keeps
  to a section "This window".
- `settings.get` no longer has the CLIs or the handbacks: only these views
  show them.
- **Not made views after all.** The daemon's details: their rules and rows
  are shared since phase 3 (`pdh_client::health`), and they matter most when
  the daemon, which would draw the view, doesn't answer. The archive: its
  list, search and reading moved to the controller in phase 3, and a view
  would lose searching as you type.
- The clients' own requests are down to 18 types in the GUI and 14 in the
  TUI.

### How a key field names its route

Providers & keys is a view too (`settings_views/keys.rs`). It settles what
decision 4 left open:

- A `secret` field may carry `credential: "<ENV_NAME>"`. On submit the
  client sends its value with `settings.credential`
  (`Request::Credential`), then the form's command **without the field**, so
  neither the plugin nor the log sees it. An empty one changes nothing;
  Remove is a button that asks first.
- `form_args` leaves such a field out in every view, and `form_keys` gives
  keys only for a view of the global host, which mounts only PDH's own
  native plugins. Elsewhere the field says it can't be filled in, and lint
  reports it: a session's plugin can't replace a key.
- What is typed and not submitted goes when the page is left.
- **Whether a key exists is asked without reading it**
  (`Credentials::has`; on macOS `security` without `-w`), when Settings
  opens, so macOS never asks the person for leave to show this page.
- A new custom provider is saved first and its key asked for after: the
  env name comes from the provider's name. Its models are lines of text
  (`id name`), since a form can't add rows.
- So no section of Settings is drawn by a client but the GUI's "This
  window".

### Markdown and code colours

Chat text, `markdown` nodes and code are drawn the same way in both
clients:

- `pdh_client::markdown` parses markdown into blocks (moved from the GUI).
  The GUI draws them with GPUI; `markdown::text_lines` draws them as
  terminal lines (words wrapped with their styles, code boxed, lists, quotes,
  tables), used by the TUI's chat and by the text render of `markdown` nodes.
- `pdh_client::highlight` stays a small tokenizer, not syntect, now with
  C, C++, JavaScript, TypeScript, Python, shell, Swift, Elixir, Rust, Go,
  JSON, TOML/YAML, SQL and diffs. `lines` follows comments and strings across
  lines; a span's kind adds types, calls, constants, keys, punctuation,
  attributes and shell variables. Each client has one colour per kind
  (`theme::code`, `view_text::code_style`).
- Tool input is coloured as JSON, and a result when it is JSON
  (`highlight::guess`).

## Consequences

- A new panel costs no client code; a new action costs one implementation
  and a key or button in each client.
- A new node kind still costs two renderers. That is the trade ADR 0007
  made.
- The GUI and TUI get each other's missing features as the phases land.
- A bug in the controller is a bug in both clients. It is also fixed once.
- A third client (web, or a native Rex block, ADR 0044 decision 9) needs a
  renderer and a `Shell`.
- Until phase 4 is done, some features still need work in both clients.

## Open questions

- Should the state both clients keep on disk (open `details`, tabs, the
  last session) move into the controller too?
- Should several Rex panes share one controller process instead of one
  connection each?
- Should a view be able to say where it prefers to open (popover, tab,
  page), beyond its region?

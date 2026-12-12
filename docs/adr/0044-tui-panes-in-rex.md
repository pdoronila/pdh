# 0044. The TUI as Rex panes: one view per pane, the daemon as the bus

- Status: accepted, 2026-12-11; phases A to D built
- Builds on: 0014 (regions, "commands describe; clients act"), 0034 (GUI
  layout), 0037 (centre pages), 0038 (global host), 0042 (view trees,
  `open` actions, `pdh_client::view_text`)
- No kernel change. `PROTOCOL_VERSION` stays 1: the one protocol addition
  (decision 3) is additive.

## Context

The GUI (ADR 0034) shows several things at once: a sidebar (Main,
Sessions, Agents, Tasks), the chat with its composer, centre tabs
(Trajectory, Plan, Todos), a side panel (Pipelines, Terminal, right
views) and centre pages (Tasks, Automations, Archive, Settings). The TUI
(`clients/tui`) is one ratatui screen: a sessions list, four tabs
(Transcript, Panels, Plugins, Log) and a composer. It cannot show the
transcript, the trajectory and the pipelines side by side, and it has no
global views (ADR 0038 left it unchanged).

Rex (Superlogical, 1.0.1 here, control API revision 31) is a terminal
multiplexer with a server, apps on macOS and other devices, remote hosts
and a scripting surface. Its Block API, for block types of your own, is
not released, so a native PDH block is not possible yet. What Rex has
today, checked against the running server and its docs
(superlogical.com/rex/docs, Automate and Customize sections):

- **Layout:** `session.new_window` and `session.new_split` take a layout
  tree (blocks with a flavor, options and a label; splits with direction
  and ratio) and an `idempotency_key`; blocks can be moved, swapped,
  zoomed, floated and labelled. The CLI wraps them (`rex split`, `rex
  run`, `rex window new`, `rex focus`, `rex api call`).
- **Block types:** "today a block is always a terminal" (What's Rex). The
  server also has `fs`, `tunnel.dial|listen` and `onboarding` creators,
  but none you can add. A terminal block offers `write`, `format`,
  `process`, `pwd`, `title`, `program_status`, `program_resume_records`,
  `ports` and more.
- **Signals from a program:** only through its terminal. The events
  reference lists session, server and terminal events, and none a program
  can name itself: `terminal.program_status_changed` / `_removed`,
  `program_resume_changed`, `title_changed`, `pwd_changed`, `bell`,
  `desktop_notification`, `progress_report`, `url_clicked`,
  `process_changed`, `ports_changed`, `child_exited`, and so on. Two of
  them are open protocols Superlogical publishes (Build for Rex):
  - **Program Status Protocol, OSC 7501** (rev 0.4):
    `ESC ] 7501 ; state=<s>:app=<id>:kind=<k>:msg=<b64>:title=<b64>:id=<path>:progress=<n> ESC \`
    with `state` idle | working | done | blocked | error | clear and
    `kind` (blocked only) permission | question | auth. A report replaces
    its record whole; records with `id`s (`a/b`) sit beside the root
    record. `working` and `blocked` drop when the process exits or a new
    prompt starts; `done` and `error` stay until the user looks. Rex shows
    it on unfocused tab headers and in the session picker.
  - **Program Resume Protocol, OSC 7577**:
    `pid=<pid>:time=<unix>:argv=<b64>,<b64>…[:cwd=<b64>]:mac=<hex>` (or
    `clear=1` instead of `argv`), where `mac` is SHA-256 of the body
    before `:mac=`, then `:`, then `$OSC7577_TOKEN`. Only possible when
    that variable is set; `time` must be within ~60 s; the environment is
    not saved. Rex resumes a report only when a **trust rule** in the
    user's `init.lua` (`rex.set("resume.trust.<name>", {command, flags,
    dir})`) matches it, and the reporting process must be the program
    the command starts.
- **Scripts:** `rex do x.lua` with `rex.on(event, fn)` runs long-lived
  handlers over those events (`init.lua` gets no events); `init.lua`
  defines actions (`rex.action`) and key bindings (`rex.bind`); an action
  can ask in Rex's command palette (`rex.ui.input`, `rex.ui.pick`), on
  every connected app. `rex.call` reaches every server method.
- **Server API:** self-describing (`rex api list --json`, `rex api
  describe <m>`), and the CLI and Lua are generated from it.

So blocks cannot message each other except as text typed into a terminal
or terminal state read back. That is too thin for PDH's panels, and it is
not needed: every PDH client already talks to the daemon, which sends each
attached session's events to every client attached to it.

## Decisions

### 1. Rex hosts the layout; the daemon is the bus

Each GUI panel becomes a `pdh-tui` process in its own Rex block, attached
to the daemon like any other client. Panes never talk to each other through
Rex. Rex owns where panes sit, keeps them running, restores them and gives
remote access; the daemon owns state and events. When the Block API ships,
a native PDH block replaces the process in a terminal block and speaks the
same daemon protocol (decision 9), so nothing built here is thrown away.

### 2. Pane mode: `pdh tui --pane <kind>`

`pdh tui` with no `--pane` is unchanged: the one-screen TUI, inside Rex or
not. With `--pane` it draws one thing full-screen:

| Pane | Shows | GUI counterpart |
|---|---|---|
| `--pane sidebar` | ◆ Main, Sessions (by workspace, ADR 0039), Agents, ☑ Tasks n, ⏱ Automations, ⊟ Archive | the sidebar |
| `--pane chat` | the selected session's transcript, approvals, composer, the mode/agent/model line | Chat tab and composer |
| `--pane view <id>` | one view tree full-screen; `<id>` is `<plugin>/<view>` (the key `panels.rs` uses), or the plugin alone when it has one view, e.g. `trajectory`, `pdh.todos`, `pdh.ui.context` | centre tabs, right views |
| `--pane view <id> --global` | one view of the global host (ADR 0038), e.g. `pdh.tasks`, `pdh.pipeline`, `pdh.automations`, `pdh.settings.skills`, `pdh.spend` | Tasks, Automations, Settings pages, Pipelines tab |
| `--pane log` | the selected session's events with the Log tab's filter | the TUI's Log tab |

A view pane reuses `panels.rs` and `pdh_client::view_text` (ADR 0042):
it is the Panels tab narrowed to one view. A `--global` pane calls
`session.global` and attaches the host (`compact: true`), as the GUI does.

The GUI's Terminal side tab has no TUI pane: in Rex it is a real Rex shell
block in the session's workspace (decision 5).

### 3. Shared selection: a client group in the daemon

The panes of one layout follow one selected session: picking a session in
the sidebar pane switches the chat, view and log panes. The daemon gains a
small, in-memory client group:

- `ui.group.join {group}` → `{session?}`: joins a group (created on first
  join) and returns its current session.
- `ui.group.select {group, session}`: sets the group's session; every
  member gets a `ui.group.selected {group, session}` notice, the sender
  included.
- `ui.group.get {group}` → `{session?}`: the group's session without
  joining (for `pdh ui group show` and `pdh views --group`).
- A group ends when its last member disconnects. Nothing is persisted.

The group key is the Rex session's id (from `rex whoami --json`), or
`--group <name>` outside Rex, so two Rex sessions can show two PDH
sessions side by side. This is coordination between clients, not a
session event: it is not written to a session log and does not go through
the bus, like `session.attach`. An older daemon answers "unknown method";
the panes then follow nothing and each pane takes `--session <id>`.

### 4. The launcher: `pdh tui --rex`

`pdh tui --rex [--workspace <dir>] [--layout <name>]` builds the panes in
the current Rex session (or a new one with `rex new` when not inside Rex)
with one `session.new_window` call (`rex api call`), a layout tree of
terminal blocks running `pdh tui --pane …` with labels `pdh:sidebar`,
`pdh:chat`, `pdh:view:<id>`, and an `idempotency_key` so a retry creates
nothing twice. The default layout:

```
┌──────────┬─────────────────────────┬──────────────┐
│ sidebar  │ chat                    │ view         │
│  (18%)   │                         │  trajectory  │
│          │                         ├──────────────┤
│          │                         │ view --global│
│          │                         │  pdh.pipeline│
├──────────┴─────────────────────────┴──────────────┤
│ shell (session workspace, 25%)                    │
└───────────────────────────────────────────────────┘
```

Other views open as Rex tabs or splits on demand (decision 6). Layouts
are named trees in the TUI's code first; making them a setting is an open
question.

**Finding Rex.** `PDH_REX`, then `rex` on `PATH`, then
`/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex`.
The launcher calls `rex whoami --json` and refuses with one message when
no server answers, and checks the methods it uses with `rex api list -q`
(an older server answers `method_not_found`) rather than comparing
`api_revision`. PDH drives Rex through the CLI with `--json`, not its
socket protocol: the CLI is the surface Rex documents for scripts.

### 5. Telling Rex what a pane is doing

- **Status (OSC 7501, `app=pdh`).** Every `pdh-tui` reports it, the
  one-screen TUI included, inside Rex or not: the spec lets a program
  report without asking first, terminals must ignore an OSC they don't
  know, and other terminals may adopt it. `--no-status` turns it off. The
  chat pane's root record, and the one-screen TUI's, follow the session
  shown:

  | Session | Report |
  |---|---|
  | turn running | `working`, `msg` = the current step (tool name) |
  | tool approval waiting | `blocked`, `kind=permission`, `msg` = the tool and target |
  | plan submitted (Plan tab), `loop.continue` "Continue?" | `blocked`, `kind=question` |
  | provider key or `claude auth login` needed | `blocked`, `kind=auth` |
  | turn finished while the pane was not focused | `done`, `msg` = the turn's last line |
  | turn failed | `error`, `msg` = the error |
  | otherwise | `idle` |

  The sidebar pane, and the one-screen TUI (which attaches to every live
  session already), report one child record per other session that is
  working or waiting (`id=s/<short id>`, `title` = the session title), so
  Rex's session picker and tab header show which agents need you. Reports
  go out on change only, debounced (≤ 2 a second); `clear` on exit.
- **Restart (OSC 7577).** When `OSC7577_TOKEN` is set, each `pdh-tui`
  (one-screen or pane) reports how to start it again: `argv` = the
  absolute path of `pdh-tui` (the process `pdh tui` execs, so Rex's "the
  reporting process is the program" check holds) plus its `--pane …`
  arguments and `--group <id>` if any, and `--home <dir>` when `PDH_HOME`
  is set (Rex saves no environment); `cwd` = its workspace; `mac` from
  the token. It reports again when its arguments change (a new selection
  is the group's, not the pane's, so it rarely does) and sends `clear=1`
  on a normal exit. Rex resumes it only with a trust rule, which
  `pdh.lua` provides (decision 8); without it the pane comes back as a
  shell.
- **Title:** each pane sets its title (`PDH · chat · <session title>`).
- **Focus on approval:** when an approval arrives for the selected session
  and Rex's focus is elsewhere in the window, the chat pane focuses itself
  (`rex focus <its block>`), unless `--no-steal-focus`.
- **Shell:** the shell block runs the user's shell in the selected
  session's workspace; a new selection with a different workspace opens a
  new shell block rather than typing `cd` into a running one.

### 6. `open` actions go to Rex

A view's `open` action (ADR 0042) in a pane:

- `{view}` → a `rex split` beside the pane running `pdh tui --pane view`
  (focus moves to it), or focuses the block when one with that label is
  already open;
- `{session}` → `ui.group.select`;
- `{file}` → `$EDITOR` in a new Rex split; `{url}` → `rex open`;
- `{insert}`, `{copy}` → as today.

Outside Rex the same actions keep today's behaviour.

### 7. JSON listings for scripts: `pdh sessions`, `pdh views`, `pdh ui group`

`pdh` has no command that lists sessions or views (`pdh log list` lists
one session's events), and `pdh.lua` (decision 8) and any other script
need both. Three additions to the `pdh` binary, all daemon clients that
start the daemon on demand like `pdh run`, in the `--json` style of
`pdh models` and `pdh codemax stats`:

- **`pdh sessions [--all] [--json]`**: `session.list` (so not the hidden
  global host), top-level sessions by default, `--all` adds subagents.
  One row per session: the `SessionInfo` fields as the protocol has them
  (`session_id`, `title`, `workspace`, `state`, `doing`, `role`,
  `parent`, `updated`, `ended`, `outcome`, …) plus `workspace_name`
  (from `workspace.list`, ADR 0039) and `waiting` (`doing` says
  "waiting for you": an approval or a "Continue?" is open). Main first, then by `updated`, newest first.
  Without `--json`, a table.
- **`pdh views [<session> | --group <g>] [--global] [--json]`**: the
  views a session shows, read with `log.read {compact: true}` and folded
  the way clients fold them (`pdh_client`), so nothing attaches.
  `<session>` is an id, a unique prefix or `last` (the default), as for
  `pdh log`; with `--group`, the group's selected session. `--global` adds (alone: only)
  the global host's views. One row per view: `id` (decision 2's
  `<plugin>/<view>` or plugin), `plugin`, `view`, `region` and `title`
  (from `ui.view.updated`, `Transcript.view_meta`), `global`, and
  `pane`, the `pdh tui`
  arguments that open it (`["--pane", "view", "<id>", "--global"?]`),
  so a script doesn't build them.
- **`pdh ui group select <group> <session>`** and
  **`pdh ui group show <group> [--json]`**: `ui.group.select` and the
  group's current session, for scripts that steer a layout. `pdh ui`
  already holds `preview`.

`pdh.lua` passes Rex's own session id (`ctx.session_id`) as the group,
which is the key the launcher used (decision 3).

### 8. Rex actions and palette (optional)

PDH ships `clients/tui/rex/pdh.lua`, which the user loads from their
`init.lua` (`dofile`, or `pdh tui --rex --install-lua` prints the line to
add; PDH never edits `init.lua`). It holds:

- **The resume trust rule**, opt-in as Rex requires:

  ```lua
  rex.set("resume.trust.pdh", {
    command = { "pdh-tui" },
    flags = {
      ["--pane"]    = { "keep", values = "many" },
      ["--global"]  = "keep",
      ["--session"] = { "keep", values = 1 },
      ["--group"]   = { "keep", values = 1 },
      ["--home"]    = { "keep", values = 1 },
      ["--no-status"] = "keep",
    },
  })
  ```
- **Actions** bound to keys, each running `pdh … --json` (decision 7)
  and asking with `rex.ui.pick`:
  - "PDH: Switch session…": items from `pdh sessions --json` (title,
    `workspace_name` as subtitle, `doing` or "waiting" as detail), then
    `pdh ui group select <rex session> <id>`;
  - "PDH: Open view…": items from `pdh views --group <rex session>
    --global --json`, then a `rex split` beside the focused block running
    `pdh-tui` with the row's `pane` arguments and `--group`;
  - "PDH: New session…": `rex.ui.input` for the first message.

  They work from Rex on any device, the iPhone app included, because a
  palette question goes to every connected app.

Without it, panes run and report status; they just don't come back
after a server restart, and there are no palette actions.

### 9. When the Block API ships

A `dev.pdh.view` block creator replaces `pdh tui --pane view` and draws
view trees natively (charts, images, real widgets), and `dev.pdh.chat`
replaces the chat pane. They join the same client group and speak the same
daemon protocol; the launcher swaps flavors in its layout tree. That
change gets its own ADR.

## Phases

- **A. View panes and listings.** `--pane view <id> [--global]
  [--session <id>]`, `--pane log`, `pdh sessions`, `pdh views`, and
  OSC 7501 status from the one-screen TUI. Useful in any terminal, Rex or
  not.
- **B. Sidebar and chat panes, the client group.** Split the sidebar and
  chat out of `app.rs` behind `--pane`; `ui.group.*` in the protocol and
  daemon; `--group`; `pdh ui group`.
- **C. Rex.** `pdh tui --rex`, finding Rex, the default layout, OSC 7577,
  title, focus on approval, the shell block, `open` to Rex.
- **D. `pdh.lua`**: the trust rule, actions and palette.

## As built

### Phase A

- `pdh-tui` parses `--pane view <id> [--global]`, `--pane log`,
  `--session <id>` (an id, or a unique prefix or suffix), `--home <dir>`
  and `--no-status` (`clients/tui/src/main.rs`, `parse_args`). A pane is
  the whole TUI's machinery with one thing drawn (`ui::draw_pane`): it
  opens only its own session, sends no desktop notifications, answers no
  approvals and cancels no turn (Ctrl-C only arms quitting). A view pane
  acts on its view's actions only (`App::shown_views`); a missing view
  lists the ones the session has.
- `view_model::view_id` and `find_view` (pdh-client) define view ids for
  both the panes and `pdh views`.
- OSC 7501 (`clients/tui/src/rex_osc.rs`): the whole TUI reports; view
  and log panes don't. The mapping is decision 5's
  table, with two readings of it: `kind=auth` is a failed turn whose
  error names a key or a login (401, "not logged in", "API key"), since
  nothing else says so; `done` is a turn that ended while the terminal
  was unfocused (crossterm focus events), cleared on focus. Checked in
  Rex: `program_status` shows the record with the session title.
- `pdh sessions` and `pdh views` (`crates/pdh-daemon/src/listcli.rs`,
  `main.rs`). `pdh views` with no session takes the newest one in
  `session.list` rather than `pdh log`'s newest folder, which can be the
  global host; naming the global host by id gives its views as global.
  `--group` came in phase B.

### Phase B

- Protocol: `ui.group.join`, `ui.group.select`, `ui.group.get` → `UiGroup
  {session_id?}`, notice `ui.group.selected {group, session_id}`. The
  daemon's hub (`crates/pdh-daemon/src/ui_group.rs`, like the capture
  hub) keeps groups by name with their members' outbound channels;
  `select` may come from a connection that never joined (a script), and
  such a group lasts until a member joins and the last one leaves.
- `--pane sidebar` (the sessions list and the agents; Enter picks) and
  `--pane chat` (transcript, approvals, composer; Tab moves between the
  two; no session list or other tabs). `--group <g>` goes with any pane,
  not with `--session` (a pin). The sidebar and the chat announce a
  session they choose that the group hasn't heard of (`App::to_announce`),
  so a notice never echoes back; view and log panes only follow; global
  and pinned panes stay put. A pane joins again on every reconnect and
  takes the group's session.
- Who does what: the whole TUI and the sidebar open every live session
  and send desktop notifications; the chat and the whole TUI take turns,
  answer approvals and cancel. Status scopes (`rex_osc::Scope`): whole
  TUI all records, chat the root only, sidebar the children only (every
  busy session, the shown one included), view and log none.
- `pdh ui group select <g> <session>` (a prefix resolves as for `pdh
  log`; an ambiguous one is refused) and `pdh ui group show <g>`;
  `pdh views --group <g>` lists the group's session's views.
- Checked in Rex: a sidebar, a chat and a log pane in one group follow
  `pdh ui group select` and the sidebar's Enter; the chat's
  `program_status` moves with it.

### Phase C

- `clients/tui/src/rex.rs`: finding the CLI (`PDH_REX`, `PATH`, Rex.app),
  `whoami`, `api list -q` for the methods used, the default layout tree,
  `split`, `focus`, `open`, blocks by label (`session.list_blocks`). Pane
  blocks run `pdh-tui` by absolute path with `shell: "none"`; the shell
  block is the user's shell in the workspace.
- `pdh tui --rex [--workspace <dir>]`: in a Rex terminal, a new tab
  ("PDH") in that Rex session (`session.new_window`); elsewhere a new Rex
  session ("PDH <folder>", `session.create` with the window), then
  `rex do session.select` to show it, which needs Remote Control; when
  that fails it prints the command. It exits; the panes run on.
- The group: panes can't know a session id that doesn't exist yet, so
  they take `--group rex` and resolve it at start from their own block
  (`rex whoami`: `session_id`). It stays `rex` in their restart command,
  and a Rex session's id survives a restart, so a restored layout finds
  its group again. `pdh.lua`'s `ctx.session_id` is the same key.
- OSC 7577: every `pdh-tui` started where `OSC7577_TOKEN` is set reports
  its absolute path, its arguments (plus `--home` when only `PDH_HOME`
  gave it) and its working directory, and clears it on exit. Rex stores
  it (`program_resume_records`) and, without `pdh.lua`'s trust rule,
  marks it `untrusted_reason: no_rule`: the pane comes back as a shell.
- OSC 2 titles from every `pdh-tui`: `PDH · <pane> · <session>`.
- Focus: the chat pane calls `session.focus_block` on its own block when
  a new approval appears in its session (`--no-steal-focus` turns it
  off). Not checked live: the mock profile asks for no approval.
- `open` in a Rex pane (`App::rex`): `view` focuses the block labelled
  `pdh:view:<id>` or splits one below; a view pane's own view does
  nothing; `file` runs `$EDITOR [+line] <path>` through the user's shell
  in a split; `url` goes to `rex open`. Outside Rex they behave as
  before.
- Not built: the shell block doesn't follow the group to another
  workspace (decision 5's "new shell block"); that would need a
  coordinator with the shell's block id, and it can wait for a reason.

### Phase D

- `clients/tui/rex/pdh.lua`, a template compiled into `pdh-tui`;
  `pdh tui --rex --install-lua [--home <dir>]` fills in the absolute
  paths of `pdh` (beside `pdh-tui`, else `PDH_BIN`) and `pdh-tui` and
  `PDH_HOME`, and writes it beside `init.lua` (`$REX_CONFIG`'s folder,
  `$XDG_CONFIG_HOME/rex`, `~/.config/rex`), then prints the
  `require("pdh")` line to add. It never edits `init.lua`; running it
  again rewrites `pdh.lua`.
- The trust rule `resume.trust.pdh`: command `pdh-tui` by its absolute
  path (the installer's), flags `--pane` (many), `--global`, `--session`,
  `--group`, `--home`, `--no-status`, `--no-steal-focus`. `rex config
  check` lists it with 7 flags kept.
- Actions (category PDH, each with optional arguments so `rex do` can
  run them unattended): `pdh_switch_session {session?}` (pick from
  `pdh sessions --json`, then `pdh ui group select <rex session> <id>`),
  `pdh_open_view {view?, global?}` (pick from `pdh views --group <rex
  session> --global --json`; focus the block labelled `pdh:view:<id>`
  or split one below the focused block; later `pdh_open_pane`, see
  "Bringing a pane back"), `pdh_panes {workspace?}` (pick
  a workspace PDH's sessions use, or type one; runs `pdh-tui --rex` with
  `REX_PDH_SESSION` set, which the launcher takes as the Rex session to
  add the tab to). `pdh` runs with `PDH_HOME` in its environment.
- Changed from decision 8's list: no "New session…" action. Starting a
  session from Rex would mean `pdh run` with nobody at its terminal to
  answer approvals; the chat pane's Ctrl-N does it with the approval bar
  there. "Open Panes" took its place.
- Checked without touching the user's Rex config: installed into a
  scratch `REX_CONFIG` folder, `rex config check` on it (3 actions, the
  rule, no warnings), and each action run with `rex do <file> --action
  …` against a throwaway layout: the chat followed Switch Session, Open
  View split once then focused the same block, Open Panes added a tab.
- A real restore, checked on the Mac mini with `pdh.lua` in the user's
  Rex config: a `pdh tui --rex` layout, `rex server stop`, the server
  started again: Rex logged `resuming saved program … program=pdh-tui
  rule=pdh` for each pane, and the four panes came back in the same
  session with their titles, rejoined their group and showed the same
  PDH session; the shell came back in the workspace. Three fixes it
  took:
  - The rule names the path, not `pdh-tui`: by bare name Rex matched
    nothing (`no_rule`), as it looks a name up on PATH, where a build's
    `pdh-tui` isn't.
  - Layout blocks set `login: false` with `shell: "none"`: `login`
    defaults on and runs the program under `/usr/bin/login`, a program
    Rex doesn't trust a pane under (`program_differs`). `rex split
    --shell=none` sets both.
  - `--group rex` asks for the pane's session for up to 5 s: panes that
    `session.create` starts run before the session is listed. With
    `login` in front this race had been hidden.
  - Also: `rex` is looked for in `$REX_BIN_DIR` (set in every Rex
    terminal) before PATH.
  A rebuilt `pdh-tui` under running panes makes their records
  `program_differs` until they start again: Rex refuses a binary that
  changed, as it should.

### Bringing a pane back

Closing a pane in Rex lost it until a new layout. Two ways back, sharing
one placement (`rex::PaneSpec`):

- `/pane sidebar | chat | log | shell | <view id> [global]` in the TUI's
  composer (whole TUI or chat pane, in a Rex terminal; no session
  needed). It never reaches the session as a message.
- PDH: Open Pane… (`pdh_open_pane {pane?, view?, global?}`) in Rex's
  palette, which replaced PDH: Open View…: Sidebar, Chat, Log and Shell
  above the session's and the global views.

A pane whose label is open is focused instead; otherwise the sidebar
splits in to the left of the focused pane, the chat to its right, a
log, a shell or a view below. A shell starts in the group's session's
workspace. Checked in Rex: the sidebar and chat closed and reopened
with the action (twice: the second focused), the trajectory view, the
shell and the sidebar reopened with `/pane` from a chat pane.

### The GUI's other panels

Each GUI panel now has a pane. Most were already views and only needed a
name:

| GUI panel | Pane | What it is |
|---|---|---|
| Tasks page | `/pane tasks`, `--pane tasks` | `pdh.tasks` on the global host |
| Spend popup | `/pane spend` | `pdh.spend` on the global host |
| Automations | `/pane automations` | `pdh.automations` on the global host |
| Todos tab | `/pane todos` | the session's `pdh.todos` view |
| Context tab | `/pane context` | the session's `pdh.ui.context` view |
| Cost tab | `/pane cost` | the session's `pdh.ui.cost-panel` view |
| Connection light | `/pane daemon`, `--pane daemon` | native |
| Settings page | `/pane settings`, `--pane settings` | native |

`tasks`, `spend` and `automations` are short names (`rex::GLOBAL_VIEWS`)
for `<id> global`. The GUI draws the other two itself, so the TUI does
too (`clients/tui/src/native.rs`). Both are session-less: they open no
session and follow no group.

- **Daemon**: `daemon.info` every tick (1.5 s) and its round trip; the
  GUI's health rules (not connected, slower than 1,500 ms, upgrading,
  another protocol); version, pid, start, sessions loaded, binary and
  build. R twice restarts the daemon (`pdh daemon stop`; the pane starts
  a new one when it reconnects, as the GUI's Restart does).
- **Settings**: `settings.get` as rows in the GUI's sections. General,
  Agent CLIs, Providers & keys, Models, Plugins, Patches, More. Enter
  flips what a key can: default mode ask/auto, code mode, auto-approve
  merges in automations, web search & fetch (`settings.general`), a
  plugin that isn't required (`settings.plugin`), a patch
  (`settings.patch`). Each change answers with the page, which redraws.
  Skills and Spend open as panes. Rows a key can't change (keys, CLI
  logins, the codemax models) say how instead, e.g. `pdh auth add
  <provider>`. Entering keys stays in the GUI and `pdh auth`.

PDH: Open Pane… lists Daemon and Settings beside Sidebar, Chat, Log and
Shell. Checked in Rex: the daemon, settings and tasks panes side by
side; settings on the user's daemon (read-only) and on a scratch home,
where Enter flipped the `factory` patch and the row redrew. On that
home `settings.get` took tens of seconds while macOS asked whether the
rebuilt debug `pdh` may read the keychain.

A daemon started from a pane in `~` finds no `profiles/coding.toml`
(`profile::locate` falls back to the working directory). Its Settings
page then lists no plugins or patches, in the GUI too. This change
doesn't touch that.

## Consequences

- The TUI gets the GUI's side-by-side layout, and the global host's views
  (Tasks, Pipelines, Automations, Settings sections, Spend) for the first
  time.
- In Rex, PDH panes show on every device Rex reaches, and a daemon on
  another host (`rex -S devbox`) is driven from there.
- Each pane is a process with its own daemon connection: six to eight per
  layout.
- Panes draw terminal cells only: charts stay text (`view_text`) until
  decision 9.
- Any terminal that adopts OSC 7501 shows PDH's state for free; scripts
  get sessions and views without speaking the daemon protocol.
- Rex's key bindings see keys before a pane does; pane keys must avoid
  Rex's defaults.
- The layout lives in Rex, not in PDH's settings.
- One-screen `pdh tui` stays the default and is tested as today.

## Open questions

- Should layouts be a setting (`[tui.rex] layout`) or files
  (`$PDH_HOME/rex-layouts/*.json`)?
- Should a chat pane keep its own session when the group's selection
  changes (a pinned pane), e.g. to watch a pipeline stage beside Main?

## Code (planned)

- `clients/tui/src/main.rs`: argument parsing for `--pane`, `--global`,
  `--session`, `--group`, `--home` (overrides `PDH_HOME`), `--no-status`,
  `--rex`; one `App` per pane kind.
- `crates/pdh-daemon/src/main.rs` (+ a `listcli.rs`): `pdh sessions`,
  `pdh views`, `pdh ui group select|show`; USAGE and CLAUDE.md's
  commands list.
- `clients/tui/src/rex_osc.rs`: OSC 7501 reports (base64, limits:
  `msg` ≤ 2,048 bytes decoded, `title` ≤ 192) and OSC 7577 reports
  (SHA-256 `mac` with `OSC7577_TOKEN`), unit-tested against the specs'
  examples.
- `clients/tui/src/panes/`: `sidebar.rs`, `chat.rs`, `view.rs`, `log.rs`
  (from `app.rs`, `ui.rs`, `panels.rs`).
- `clients/tui/src/rex.rs`: finding Rex, `whoami`, the layout call,
  `split`/`focus`/`open`, OSC writers.
- `crates/pdh-protocol`: `UiGroupJoin`, `UiGroupSelect`, `UiGroupGet`, notice
  `UiGroupSelected`.
- `crates/pdh-daemon/src/server/`: the in-memory groups, dropped on
  disconnect.
- `clients/tui/rex/pdh.lua`.

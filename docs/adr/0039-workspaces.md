# ADR 0039: Workspaces

## Status
Accepted (daemon, protocol, client and the GUI sidebar, all done). The GUI
fetches `workspace.list` on connect, after it adds, renames or removes a
workspace or creates a session, every 30 s (20 session polls), and when a
top-level session sits in a folder no known workspace covers; not on every
1.5 s session poll. The sidebar's per-workspace counts come from the session
list it already has. Paths are compared lexically cleaned (`pdh_protocol::clean_path`:
no trailing slash, `.` or resolvable `..`); a relative folder at
auto-register is made absolute against the daemon's directory.

## Context
Sessions each carry a folder, but PDH had no notion of the projects a user
works in: the sidebar is one flat list, and the main session (ADR 0023) had
to be told absolute paths. A workspace is a named project folder PDH
remembers; sessions live inside one.

## Decision
- **Store.** `$PDH_HOME/workspaces.json` is a list of `{name, path, added}`
  (`added` RFC 3339), in the order added. Paths are absolute and unique;
  names are unique (a clash gets `-2`, `-3`, ...). The file is written whole,
  through a temp file and a rename, under a process-wide lock
  (`pdh_daemon::workspaces`).
- **Seeding.** When the list is read and the file does not exist, it is
  filled from the folders of the existing top-level sessions (no parent,
  role not `main`/`global`, folder still there) and written. After that the
  file is the truth: a removed workspace stays removed.
- **Auto-register.** A new top-level session — `session.create`, or
  `sessions.start` from the main session / `sessions@1` without `child` —
  adds its folder when it is not on the list. Subagent worktrees, pipeline
  stage children and the main/global sessions never do. A failure to write
  is logged, never fails the session.
- **Remove** only takes a folder off the list; its sessions stay.
- **Protocol** (`pdh-protocol`): `workspace.list` → `Vec<WorkspaceInfo>`
  (`name, path, added, sessions, active`: top-level, non-archived sessions in
  the folder, and of those the running or waiting ones);
  `workspace.add {path, name?}` → `WorkspaceInfo` (the folder must exist;
  the name defaults to the directory's; an already-listed path answers its
  entry); `workspace.rename {path, name}` → `WorkspaceInfo` (a taken name is
  refused); `workspace.remove {path}` → `bool`.
- **Sidebar grouping.** `pdh_client::sessions::by_workspace(sessions,
  workspaces)` groups the (nested) session list by workspace in the list's
  order, every workspace shown even when empty, a subagent with its top-level
  ancestor's group, and a trailing `None` ("Other") group for the rest,
  left out when empty.
- **Main.** The orchestrator gains `sessions.workspaces` (`[{name, path,
  sessions, active}]`, `Orchestrator::workspaces`, default empty);
  `sessions.start`'s `workspace` takes a workspace name or an absolute path;
  `sessions.list` rows carry `workspace_name`. The main persona picks the
  folder from `sessions.workspaces` and asks the user when it is unclear.
  Main's `sessions.*` allow rule covers the new tool.

## Consequences
Clients can show projects instead of a flat list and add folders before any
session exists. Workspaces are a daemon concept only; the kernel is
unchanged.

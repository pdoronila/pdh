-- PDH in Rex (ADR 0044, decision 8). Written by `pdh tui --rex --install-lua`
-- next to your init.lua; load it from there with:
--
--   require("pdh")
--
-- then `rex config reload`. PDH never edits init.lua. Running the installer
-- again rewrites this file; edit init.lua, not this, to change bindings.

local PDH = "@PDH@"           -- the `pdh` binary
local PDH_TUI = "@PDH_TUI@"   -- the `pdh-tui` binary
local PDH_HOME = @PDH_HOME@   -- $PDH_HOME for the panes, or nil

-- Session restore: Rex restarts PDH's panes after a server restart only
-- for a command a trust rule names (Resume Rules). Panes report
-- `<path>/pdh-tui --pane … --group rex [--home …]` (OSC 7577). The rule
-- names that path: by bare name Rex only matches a program it finds on
-- PATH, and a build's pdh-tui usually isn't. Moved the binary? Run the
-- installer again.
rex.set("resume.trust.pdh", {
  command = { PDH_TUI },
  flags = {
    ["--pane"] = { "keep", values = "many" },
    ["--global"] = "keep",
    ["--session"] = { "keep", values = 1 },
    ["--group"] = { "keep", values = 1 },
    ["--home"] = { "keep", values = 1 },
    ["--no-status"] = "keep",
    ["--no-steal-focus"] = "keep",
  },
})

local SHELL = "com.superlogical.terminal.shell"

-- `pdh <args…>` with its JSON answer decoded.
local function pdh(args)
  local argv = { PDH }
  for _, a in ipairs(args) do
    argv[#argv + 1] = a
  end
  local env = nil
  if PDH_HOME ~= nil then
    env = { PDH_HOME = PDH_HOME }
  end
  local r, err = rex.exec(argv, { env = env, timeout = 20 })
  if r == nil then
    error("pdh: " .. tostring(err), 0)
  end
  if not r.ok then
    error("pdh " .. table.concat(args, " ") .. ": " .. r.stderr, 0)
  end
  return r.stdout
end

local function pdh_json(args)
  return rex.json.decode(pdh(args))
end

-- The block labelled `label` in this session, if any.
local function block_labelled(label)
  local blocks = rex.session.list_blocks{}
  if blocks == nil then
    return nil
  end
  for _, b in ipairs(blocks.blocks or {}) do
    if b.label == label then
      return b.block_id
    end
  end
  return nil
end

rex.action{
  name = "pdh_switch_session",
  title = "PDH: Switch Session…",
  description = "Show another PDH session in this Rex session's PDH panes.",
  category = "PDH",
  args = { session = "string?" },
  run = function(ctx, args)
    local id = args.session
    if id == nil then
      local items = {}
      for _, s in ipairs(pdh_json({ "sessions", "--json" })) do
        local detail = s.state
        if s.waiting then
          detail = "waiting"
        elseif s.doing ~= nil then
          detail = s.doing
        end
        items[#items + 1] = {
          id = s.session_id,
          title = s.title or s.session_id,
          subtitle = s.workspace_name,
          detail = detail,
          icon = "terminal",
        }
      end
      if #items == 0 then
        error("no PDH sessions", 0)
      end
      id = rex.ui.pick{ title = "PDH session", placeholder = "Filter sessions", items = items }
      if id == nil then
        return
      end
    end
    pdh({ "ui", "group", "select", ctx.session_id, id })
    return { session_id = id }
  end,
}

-- Where each pane goes beside the focused one (as `/pane` in the TUI):
-- the sidebar left, the chat right, the rest below.
local PLACES = {
  sidebar = { "horizontal", "before" },
  chat = { "horizontal", "after" },
}

-- The PDH session's workspace for this Rex session's group, if any.
local function group_workspace(group)
  local id = pdh({ "ui", "group", "show", group }):gsub("%s+$", "")
  for _, s in ipairs(pdh_json({ "sessions", "--all", "--json" })) do
    if s.session_id == id then
      return s.workspace
    end
  end
  return nil
end

rex.action{
  name = "pdh_open_pane",
  title = "PDH: Open Pane…",
  description = "Bring back PDH's sidebar, chat, log or shell, or open the daemon, Settings or a view, in a split.",
  category = "PDH",
  keywords = "view sidebar chat log shell daemon settings tasks todos context cost spend reopen",
  -- pane: sidebar | chat | log | shell | daemon | settings | view; view: a view id.
  args = { pane = "string?", view = "string?", global = "boolean?" },
  run = function(ctx, args)
    local pane, id, global = args.pane, args.view, args.global == true
    if pane == nil and id ~= nil then
      pane = "view"
    end
    if pane == nil then
      local items, by_key = {
        { id = "pane:sidebar", title = "Sidebar", subtitle = "Sessions and agents", icon = "terminal" },
        { id = "pane:chat", title = "Chat", subtitle = "Transcript, approvals, composer", icon = "terminal" },
        { id = "pane:log", title = "Log", subtitle = "The session's events", icon = "document" },
        { id = "pane:shell", title = "Shell", subtitle = "In the session's workspace", icon = "terminal" },
        { id = "pane:daemon", title = "Daemon", subtitle = "Health, details, restart", icon = "terminal" },
        { id = "pane:settings", title = "Settings", subtitle = "Switches, plugins, patches, keys", icon = "terminal" },
      }, {}
      for _, v in ipairs(pdh_json({ "views", "--group", ctx.session_id, "--global", "--json" })) do
        local key = (v.global and "global:" or "session:") .. v.id
        by_key[key] = v
        items[#items + 1] = {
          id = key,
          title = v.title,
          subtitle = v.id,
          detail = v.global and "global" or v.region,
          icon = "star",
        }
      end
      local key = rex.ui.pick{ title = "PDH pane", placeholder = "Filter panes and views", items = items }
      if key == nil then
        return
      end
      if key:sub(1, 5) == "pane:" then
        pane = key:sub(6)
      else
        pane, id, global = "view", by_key[key].id, by_key[key].global
      end
    end
    local label, command, cwd
    if pane == "shell" then
      label, cwd = "shell", group_workspace(ctx.session_id)
    elseif pane == "view" then
      if id == nil then
        error("pane=view needs view=<id>", 0)
      end
      label, command = "pdh:view:" .. id, { PDH_TUI, "--pane", "view", id }
      if global then
        command[#command + 1] = "--global"
      end
    elseif pane == "sidebar" or pane == "chat" or pane == "log" or pane == "daemon" or pane == "settings" then
      label, command = "pdh:" .. pane, { PDH_TUI, "--pane", pane }
    else
      error("unknown pane " .. tostring(pane) .. " (sidebar, chat, log, shell, daemon, settings, view)", 0)
    end
    local open = block_labelled(label)
    if open ~= nil then
      rex.session.focus_block{ block_id = open }
      return { block_id = open }
    end
    local options = { cwd = cwd }
    if command ~= nil then
      command[#command + 1] = "--group"
      command[#command + 1] = "rex"
      if PDH_HOME ~= nil then
        command[#command + 1] = "--home"
        command[#command + 1] = PDH_HOME
      end
      -- Not under a shell or `login`: Rex trusts the pane for restore.
      options = { command = command, shell = "none", login = false, cwd = cwd }
    end
    local place = PLACES[pane] or { "vertical", "after" }
    local split, err = rex.session.new_split{
      anchor_id = ctx.block_id,
      direction = place[1],
      side = place[2],
      focus = true,
      layout = rex.layout.block{ flavor = SHELL, label = label, options = options },
    }
    if err ~= nil then
      error(err, 0)
    end
    return { block_id = split.block_ids[1] }
  end,
}

rex.action{
  name = "pdh_panes",
  title = "PDH: Open Panes",
  description = "PDH's sidebar, chat, views and a shell in a new tab of this session.",
  category = "PDH",
  args = { workspace = "string?" },
  run = function(ctx, args)
    local workspace = args.workspace
    if workspace == nil then
      -- The folders PDH's sessions work in, or one typed in.
      local items, seen = {}, {}
      for _, s in ipairs(pdh_json({ "sessions", "--json" })) do
        local w = s.workspace
        if w ~= nil and not seen[w] then
          seen[w] = true
          items[#items + 1] = { id = w, title = s.workspace_name or w, subtitle = w, icon = "folder" }
        end
      end
      local pick = rex.ui.pick{
        title = "PDH workspace",
        placeholder = "A folder, or type a path",
        items = items,
        allow_other = true,
      }
      if pick == nil then
        return
      end
      if type(pick) == "table" then
        pick = pick.text
      end
      workspace = pick
    end
    local argv = { PDH_TUI, "--rex", "--workspace", workspace }
    if PDH_HOME ~= nil then
      argv[#argv + 1] = "--home"
      argv[#argv + 1] = PDH_HOME
    end
    -- `--rex` adds a tab to the Rex session its terminal is in; here there
    -- is no terminal, so name the session.
    local r, err = rex.exec(argv, { env = { REX_PDH_SESSION = ctx.session_id }, timeout = 20 })
    if r == nil then
      error(tostring(err), 0)
    end
    if not r.ok then
      error(r.stderr, 0)
    end
  end,
}

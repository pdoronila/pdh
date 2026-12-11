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

rex.action{
  name = "pdh_open_view",
  title = "PDH: Open View…",
  description = "Open one of the PDH session's views (or the global ones) in a split.",
  category = "PDH",
  args = { view = "string?", global = "boolean?" },
  run = function(ctx, args)
    local id, global = args.view, args.global == true
    if id == nil then
      local rows = pdh_json({ "views", "--group", ctx.session_id, "--global", "--json" })
      local items, by_key = {}, {}
      for _, v in ipairs(rows) do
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
      if #items == 0 then
        error("no PDH views", 0)
      end
      local key = rex.ui.pick{ title = "PDH view", placeholder = "Filter views", items = items }
      if key == nil then
        return
      end
      id, global = by_key[key].id, by_key[key].global
    end
    local label = "pdh:view:" .. id
    local open = block_labelled(label)
    if open ~= nil then
      rex.session.focus_block{ block_id = open }
      return { block_id = open }
    end
    local command = { PDH_TUI, "--pane", "view", id }
    if global then
      command[#command + 1] = "--global"
    end
    command[#command + 1] = "--group"
    command[#command + 1] = "rex"
    if PDH_HOME ~= nil then
      command[#command + 1] = "--home"
      command[#command + 1] = PDH_HOME
    end
    local split, err = rex.session.new_split{
      anchor_id = ctx.block_id,
      direction = "vertical",
      side = "after",
      focus = true,
      layout = rex.layout.block{
        flavor = SHELL,
        label = label,
        -- Not under a shell or `login`: Rex trusts the pane for restore.
        options = { command = command, shell = "none", login = false },
      },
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

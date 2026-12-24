local rpc = require("rholet.rpc")
local states = require("rholet.state")

local M = {}

M.config = {
  --- How to run rh. Add `--remote ssh://host` to work with another machine.
  command = { "rh" },
  window = "botright vsplit",
  render_interval_ms = 50,
}

local RECONNECT_MS = 1000

---@class rholet.Client
---@field rpc rholet.Rpc?
---@field session string?
---@field snapshot table?
---@field buffer integer?
local client = {}

function M.setup(options)
  M.config = vim.tbl_deep_extend("force", M.config, options or {})
end

local function notify(text, level)
  vim.notify("rholet: " .. text, level or vim.log.levels.INFO)
end

local function draw()
  client.drawing = false
  local buffer, snapshot = client.buffer, client.snapshot
  if not (buffer and snapshot and vim.api.nvim_buf_is_valid(buffer)) then
    return
  end
  local windows = vim.fn.win_findbuf(buffer)
  local count = vim.api.nvim_buf_line_count(buffer)
  local following = vim.tbl_filter(function(window)
    return vim.api.nvim_win_get_cursor(window)[1] >= count
  end, windows)
  vim.bo[buffer].modifiable = true
  vim.api.nvim_buf_set_lines(buffer, 0, -1, false, states.render(snapshot.state))
  vim.bo[buffer].modifiable = false
  for _, window in ipairs(following) do
    vim.api.nvim_win_set_cursor(window, { vim.api.nvim_buf_line_count(buffer), 0 })
  end
  vim.b[buffer].rholet_status = states.status(snapshot.state)
  for _, window in ipairs(windows) do
    local title = snapshot.state.title or client.session
    vim.wo[window].winbar = ("%s  [%s]"):format(title:gsub("%%", "%%%%"), vim.b[buffer].rholet_status)
  end
end

local function schedule_draw()
  if not client.drawing then
    client.drawing = true
    vim.defer_fn(draw, M.config.render_interval_ms)
  end
end

local function open_window()
  if not (client.buffer and vim.api.nvim_buf_is_valid(client.buffer)) then
    client.buffer = vim.api.nvim_create_buf(false, true)
    vim.bo[client.buffer].filetype = "markdown"
    vim.bo[client.buffer].modifiable = false
    vim.api.nvim_buf_set_name(client.buffer, "rholet://session")
  end
  if #vim.fn.win_findbuf(client.buffer) == 0 then
    local previous = vim.api.nvim_get_current_win()
    vim.cmd(M.config.window)
    vim.api.nvim_win_set_buf(0, client.buffer)
    vim.wo.wrap = true
    vim.wo.linebreak = true
    vim.api.nvim_set_current_win(previous)
  end
end

local connect

local function subscribe()
  client.rpc.request("session.subscribe", nil, function(err, snapshot)
    if err then
      return notify(err.message, vim.log.levels.ERROR)
    end
    client.snapshot = snapshot
    schedule_draw()
  end)
end

local function on_notification(method, event)
  if method == "events.lagged" then
    subscribe()
  elseif method == "session.closed" then
    notify("the session was stopped")
    M.close()
  elseif method == "event" and client.snapshot then
    states.apply(client.snapshot, event)
    if event.type == "approval.requested" then
      notify("waiting for approval: " .. event.approval.title, vim.log.levels.WARN)
    elseif event.type == "notice" and event.notice.level ~= "info" then
      notify(event.notice.text, vim.log.levels.WARN)
    end
    schedule_draw()
  end
end

local function attach(id)
  client.rpc.request("sessions.attach", { session_id = id }, function(err, result)
    if err then
      notify(err.message, vim.log.levels.ERROR)
      return M.close()
    end
    client.session = result.session_id
    subscribe()
  end)
end

--- Calls `choose` once the broker answers, and again whenever the connection was lost.
connect = function(choose)
  local command = vim.list_extend(vim.deepcopy(M.config.command), { "connect" })
  local started, result = pcall(rpc.start, command, on_notification, function(message)
    client.rpc = nil
    if not client.session then
      return notify(message, vim.log.levels.ERROR)
    end
    notify("connection lost, reconnecting", vim.log.levels.WARN)
    vim.defer_fn(function()
      if client.session and not client.rpc then
        connect(function()
          attach(client.session)
        end)
      end
    end, RECONNECT_MS)
  end)
  if not started then
    return notify(result, vim.log.levels.ERROR)
  end
  client.rpc = result
  choose()
end

local function create()
  client.rpc.request("sessions.create", { cwd = vim.fn.getcwd() }, function(err, result)
    if err then
      return notify(err.message, vim.log.levels.ERROR)
    end
    attach(result.session_id)
  end)
end

--- Opens a session: the given one, a new one, or the latest of the working directory.
---@param options { session: string?, new: boolean? }?
function M.open(options)
  options = options or {}
  if client.session and not options.new and (not options.session or options.session == client.session) then
    return open_window()
  end
  M.close()
  open_window()
  connect(function()
    if options.session then
      return attach(options.session)
    elseif options.new then
      return create()
    end
    client.rpc.request("sessions.list", nil, function(err, sessions)
      if err then
        return notify(err.message, vim.log.levels.ERROR)
      end
      for _, session in ipairs(sessions) do
        if session.cwd == vim.uv.fs_realpath(vim.fn.getcwd()) and not session.parent then
          return attach(session.id)
        end
      end
      create()
    end)
  end)
end

local function call(method, params)
  if not (client.rpc and client.snapshot) then
    return notify("no session is open", vim.log.levels.ERROR)
  end
  client.rpc.request(method, params, function(err, result)
    if err then
      notify(err.message, vim.log.levels.ERROR)
    elseif type(result) == "table" and result.output and result.output ~= "" then
      notify(result.output)
    end
  end)
end

--- Sends a prompt or a /command. Asks for one when `text` is empty.
---@param text string?
function M.send(text)
  if text and text ~= "" then
    return call("session.prompt", { text = text })
  end
  vim.ui.input({ prompt = "rholet> " }, function(input)
    if input and vim.trim(input) ~= "" then
      call("session.prompt", { text = input })
    end
  end)
end

--- Answers the oldest open approval.
---@param decision "allow"|"allow_always"|"deny"
---@param reason string?
function M.respond(decision, reason)
  local approval = client.snapshot and client.snapshot.state.approvals[1]
  if not approval then
    return notify("nothing waits for approval")
  end
  call("approval.respond", { approval_id = approval.id, decision = decision, reason = reason })
end

function M.cancel()
  call("session.cancel")
end

--- Disconnects and leaves the session running.
function M.close()
  if client.rpc then
    client.rpc.stop()
  end
  client.rpc, client.session, client.snapshot = nil, nil, nil
end

--- "idle", "working", "approval", or nil without a session. For status lines.
function M.status()
  return client.snapshot and states.status(client.snapshot.state)
end

return M

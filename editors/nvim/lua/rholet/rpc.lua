local M = {}

---@class rholet.Rpc
---@field request fun(method: string, params: table?, callback: fun(err: table?, result: any)?)
---@field stop fun()

--- Runs `command` and speaks newline-delimited JSON-RPC with it.
---@param command string[]
---@param on_notification fun(method: string, params: any)
---@param on_exit fun(message: string)
---@return rholet.Rpc
function M.start(command, on_notification, on_exit)
  local next_id = 0
  local pending = {}
  local rest = ""
  local errors = ""
  local stopped = false

  local function receive(line)
    local message = vim.json.decode(line, { luanil = { object = true, array = true } })
    if message.method then
      on_notification(message.method, message.params)
      return
    end
    local callback = pending[message.id]
    pending[message.id] = nil
    if callback then
      callback(message.error, message.result)
    end
  end

  local process
  process = vim.system(command, {
    stdin = true,
    stdout = vim.schedule_wrap(function(_, data)
      if not data or stopped then
        return
      end
      local lines = vim.split(rest .. data, "\n", { plain = true })
      rest = table.remove(lines)
      for _, line in ipairs(lines) do
        if line ~= "" then
          receive(line)
        end
      end
    end),
    stderr = function(_, data)
      errors = (errors .. (data or "")):sub(-2000)
    end,
  }, vim.schedule_wrap(function()
    if not stopped then
      on_exit(vim.trim(errors))
    end
  end))

  return {
    request = function(method, params, callback)
      next_id = next_id + 1
      pending[next_id] = callback
      local request = { jsonrpc = "2.0", id = next_id, method = method, params = params or vim.empty_dict() }
      process:write(vim.json.encode(request) .. "\n")
    end,
    stop = function()
      stopped = true
      process:write(nil)
      process:kill("sigterm")
    end,
  }
end

return M

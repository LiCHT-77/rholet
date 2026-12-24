local M = {}

local handlers = {}

local function find(list, key, value)
  for i = #list, 1, -1 do
    if list[i][key] == value then
      return list[i], i
    end
  end
end

local function upsert(list, key, item)
  local _, index = find(list, key, item[key])
  list[index or #list + 1] = item
end

local function remove(list, key, value)
  local _, index = find(list, key, value)
  if index then
    table.remove(list, index)
  end
end

handlers["session.updated"] = function(state, event)
  state.title = event.title or state.title
  state.model = event.model or state.model
end
handlers["turn.started"] = function(state, event)
  state.turn = event.turn_id
end
handlers["turn.finished"] = function(state, event)
  state.turn = nil
  state.last_outcome = event.outcome
end
handlers["prompt.queued"] = function(state, event)
  table.insert(state.queue, event.prompt)
end
handlers["prompt.dequeued"] = function(state, event)
  remove(state.queue, "id", event.prompt_id)
end
handlers["message.started"] = function(state, event)
  upsert(state.messages, "id", event.message)
end
handlers["message.finished"] = handlers["message.started"]
handlers["message.discarded"] = function(state, event)
  remove(state.messages, "id", event.message_id)
end
handlers["message.block"] = function(state, event)
  local message = find(state.messages, "id", event.message_id)
  if message then
    table.insert(message.blocks, event.block)
  end
end
handlers["message.delta"] = function(state, event)
  local message = find(state.messages, "id", event.message_id)
  if not message then
    return
  end
  local last = message.blocks[#message.blocks]
  if last and last.type == event.kind and not last.provider_data then
    last.text = last.text .. event.text
  else
    table.insert(message.blocks, { type = event.kind, text = event.text })
  end
end
handlers["tool.started"] = function(state, event)
  upsert(state.tools, "call_id", event.run)
end
handlers["tool.status"] = function(state, event)
  local run = find(state.tools, "call_id", event.call_id)
  if run then
    run.status = event.status
  end
end
handlers["tool.finished"] = function(state, event)
  local run = find(state.tools, "call_id", event.call_id)
  if run then
    run.status, run.content = event.status, event.content
  end
end
handlers["approval.requested"] = function(state, event)
  upsert(state.approvals, "id", event.approval)
end
handlers["approval.resolved"] = function(state, event)
  remove(state.approvals, "id", event.approval_id)
end
handlers["notice"] = function(state, event)
  table.insert(state.notices, event.notice)
end

--- Applies an event that the snapshot does not contain yet.
function M.apply(snapshot, event)
  if event.seq <= snapshot.seq then
    return
  end
  snapshot.seq = event.seq
  local handler = handlers[event.type]
  if handler then
    handler(snapshot.state, event)
  end
end

function M.status(state)
  if #state.approvals > 0 then
    return "approval"
  end
  return (state.turn or #state.queue > 0) and "working" or "idle"
end

local MARKS = {
  pending = "…",
  running = "…",
  awaiting_approval = "?",
  completed = "✓",
  denied = "−",
  cancelled = "−",
}

local function append(lines, text, prefix)
  for _, line in ipairs(vim.split(text, "\n", { plain = true })) do
    table.insert(lines, (prefix or "") .. line)
  end
end

--- The session as Markdown lines.
function M.render(state)
  local lines = {}
  for _, message in ipairs(state.messages) do
    append(lines, message.role == "user" and "## You" or "## Rholet")
    append(lines, "")
    for _, block in ipairs(message.blocks) do
      if block.type == "text" then
        append(lines, vim.trim(block.text))
        append(lines, "")
      elseif block.type == "image" then
        append(lines, "[" .. block.media_type .. "]")
        append(lines, "")
      elseif block.type == "tool_call" then
        local run = find(state.tools, "call_id", block.id)
        append(lines, ("- %s %s"):format(run and MARKS[run.status] or "✗", run and run.title or block.name))
        if run and run.status == "failed" then
          for _, content in ipairs(run.content or {}) do
            append(lines, content.text or "", "      ")
          end
        end
        append(lines, "")
      end
    end
  end
  for _, prompt in ipairs(state.queue) do
    append(lines, "> " .. (prompt.blocks[#prompt.blocks].text or "[image]"):gsub("\n", " "))
    append(lines, "")
  end
  if not state.turn and state.last_outcome and state.last_outcome.type == "failed" then
    append(lines, "**Failed:** " .. state.last_outcome.error)
  end
  for _, approval in ipairs(state.approvals) do
    append(lines, "**Allow this?** " .. approval.title:gsub("\n", " "))
    if approval.detail ~= "" then
      append(lines, "```diff")
      append(lines, approval.detail)
      append(lines, "```")
    end
    append(lines, ":RholetApprove, :RholetApprove! or :RholetDeny")
  end
  while lines[#lines] == "" do
    table.remove(lines)
  end
  return lines
end

return M

if vim.g.loaded_rholet then
  return
end
vim.g.loaded_rholet = true

local function command(name, run, options)
  vim.api.nvim_create_user_command(name, function(args)
    run(require("rholet"), args)
  end, options)
end

command("Rholet", function(rholet, args)
  rholet.open({ session = args.args ~= "" and args.args or nil, new = args.bang })
end, { nargs = "?", bang = true, desc = "Open a session: the latest here, the given one, or with ! a new one" })

command("RholetSend", function(rholet, args)
  local text = args.args
  if args.range > 0 then
    local lines = vim.api.nvim_buf_get_lines(0, args.line1 - 1, args.line2, false)
    local where = ("%s:%d-%d"):format(vim.fn.expand("%:."), args.line1, args.line2)
    text = ("%s\n\n%s\n```\n%s\n```"):format(text, where, table.concat(lines, "\n"))
  end
  rholet.send(vim.trim(text))
end, { nargs = "*", range = true, desc = "Send a prompt, with the selected lines when there is a range" })

command("RholetApprove", function(rholet, args)
  rholet.respond(args.bang and "allow_always" or "allow")
end, { bang = true, desc = "Allow the waiting tool call, with ! also later ones like it" })

command("RholetDeny", function(rholet, args)
  rholet.respond("deny", args.args ~= "" and args.args or nil)
end, { nargs = "*", desc = "Refuse the waiting tool call, optionally with a reason" })

command("RholetCancel", function(rholet)
  rholet.cancel()
end, { desc = "Cancel the running turn" })

command("RholetClose", function(rholet)
  rholet.close()
end, { desc = "Disconnect; the session goes on" })

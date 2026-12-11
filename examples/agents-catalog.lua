#!/usr/bin/assay
-- List the assay.agents catalog (secret-free), and optionally ask one agent.
-- Catalog file: ASSAY_AGENTS_FILE, default ~/.config/assay/agents.lua
-- Ask (opt-in, may cost the target agent's allowance):
--   AGENTS_ASK_ID=mybot AGENTS_ASK_REQUEST="what you need" assay examples/agents-catalog.lua

local agents = require("assay.agents")

local catalog = agents.list()
if #catalog == 0 then
  log.info("Catalog is empty. Add entries to " .. (agents.catalog.default_file() or "ASSAY_AGENTS_FILE"))
end
for _, entry in ipairs(catalog) do
  log.info(("%s [%s] %s"):format(
    entry.id,
    entry.transport,
    entry.description or ""
  ))
end

local ask_id = env.get("AGENTS_ASK_ID")
if ask_id and ask_id ~= "" then
  local res, err = agents.ask(ask_id, {
    agent = env.get("AGENTS_ASK_AGENT") or "assay-example",
    request = env.get("AGENTS_ASK_REQUEST") or "Connectivity test from the assay.agents example. Please reply confirming receipt.",
    why = env.get("AGENTS_ASK_WHY") or "Example run against a configured catalog agent",
    wait = 120,
  })
  if not res then
    error(tostring(err))
  end
  log.info(("ask %s -> HTTP %d"):format(ask_id, res.status))
  local text = res.reply
  if not text and res.reply_path then
    text = agents.reply({ path = res.reply_path })
  end
  log.info("reply: " .. tostring(text))
end

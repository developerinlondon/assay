--- @module assay.agents
--- @description Agent catalog and dispatch: one directory of the agents an assay client can ask (webhook bots, agent platforms, MCP servers), with secret references resolved at ask time. Configure entries in ~/.config/assay/agents.lua (or ASSAY_AGENTS_FILE); list them secret-free, then ask one and read its reply.
--- @category saas
--- @keywords agents, catalog, a2a, agent card, webhook, grokbot, routing, discovery, ask, reply, registry, multi-agent
--- @quickref M.catalog | assay.agents.catalog module: load, register, list, describe, get
--- @quickref M.ask(id_or_entry, opts, catalog?) -> {status, reply_path?, reply?} | nil, err | POST one ask to a catalog agent; opts.request required, opts.wait polls a file-mode reply
--- @quickref M.reply({path}) -> content | nil, err | Read a reply file at an explicit path
--- @quickref M.list(catalog?) -> [entry] | Secret-free catalog listing sorted by id
--- @quickref M.register(entry) -> true | nil, err | Register one entry for this session
--- @quickref M.card(catalog?, id) -> card | nil, err | A2A-shaped agent card for one entry, secret-free
--- @quickref M.resolve_ref(ref) -> string | nil, err | Resolve a secret reference (literal, env, file, or Vault/OpenBao field)

local catalog = require("assay.agents.catalog")
local ask = require("assay.agents.ask")

local M = {}

M.catalog = catalog
M.ask = ask.ask
M.reply = ask.reply
M.resolve_ref = ask.resolve_ref

function M.list(cat)
  return catalog.list(cat)
end

function M.register(entry)
  return catalog.register(entry)
end

function M.describe(cat, id)
  return catalog.describe(cat, id)
end

function M.load(opts)
  return catalog.load(opts)
end

function M.card(cat, id)
  return catalog.card(cat, id)
end

return M

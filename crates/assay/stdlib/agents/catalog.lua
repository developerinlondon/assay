--- @module assay.agents.catalog
--- @description Agent catalog: load, merge, and describe the named agents an assay client can ask. An entry carries a description, capabilities, a transport, and secret references only. Secret values resolve at ask time and never appear in a listing.
--- @category saas
--- @keywords agents, catalog, a2a, agent card, webhook, routing, discovery, ask, reply, registry
--- @quickref M.load(opts?) -> catalog | nil, err | Entries from opts.file (default ASSAY_AGENTS_FILE or ~/.config/assay/agents.lua), then card files in opts.dir (default ASSAY_AGENTS_DIR or ~/.config/assay/agents.d/*.lua, sorted by filename), then opts.entries, then session registrations; later sources win per agent id
--- @quickref M.register(entry) -> true | nil, err | Register one entry for this session; overrides file entries with the same id
--- @quickref M.list(catalog?) -> [entry] | Secret-free public entries sorted by id: {id, description, version, skills, can_do, transport, dispatchable, cost, approval, reply_mode}
--- @quickref M.describe(catalog?, id) -> entry | nil, err | One secret-free public entry by id
--- @quickref M.get(catalog?, id) -> entry | nil, err | Raw entry by id for ask dispatch; carries secret references, never resolved values
--- @quickref entry -> {id|name, version?, description?, skills?, can_do?, transport?, url?, url_from?, auth?, body_extra?, reply?, cost?, approval?} | No transport means advertise-only (listed, not dispatchable). transport "webhook" dispatches by POST and "command" by running entry.command with {request_file} and {reply_path} placeholders; url_from and auth token_from are references: a literal string, {env = "VAR"}, {file = "/path"}, or {vault = {addr, token_file|token_env, mount, path}, field = "name"}
--- @quickref M.card(catalog?, id) -> card | nil, err | A2A-shaped agent card: {name, description, version, skills, capabilities, supportedInterfaces, extensions}; carries no secret values or references

local ERR = { __tostring = function(e) return "agents.catalog: " .. e.message end }

local function fail(code, message)
  return nil, setmetatable({ code = code, message = message }, ERR)
end

-- Session registrations from M.register. They outrank file entries so a
-- script or test can replace one agent without writing a config file.
local session = {}

local function slugify(s)
  local out = tostring(s):lower():gsub("[^%w]+", "-"):gsub("^-+", ""):gsub("-+$", "")
  if out == "" then
    return "skill"
  end
  return out
end

-- One skills list in public output, whatever the entry used: A2A skill
-- tables stay as written; can_do strings become one-skill-per-string.
local function skills_of(entry)
  local out = {}
  if type(entry.skills) == "table" then
    for _, skill in ipairs(entry.skills) do
      if type(skill) == "table" then
        out[#out + 1] = {
          id = skill.id or slugify(skill.name or "skill"),
          name = skill.name or tostring(skill.id),
          description = skill.description,
          tags = skill.tags,
        }
      else
        out[#out + 1] = { id = slugify(skill), name = tostring(skill) }
      end
    end
    return out
  end
  if type(entry.can_do) == "table" then
    for _, skill in ipairs(entry.can_do) do
      if type(skill) == "table" then
        out[#out + 1] = {
          id = skill.id or slugify(skill.name or "skill"),
          name = skill.name or tostring(skill.id),
          description = skill.description,
          tags = skill.tags,
        }
      else
        out[#out + 1] = { id = slugify(skill), name = tostring(skill) }
      end
    end
  end
  return out
end

local function public(entry)
  return {
    id = entry.id,
    description = entry.description,
    version = entry.version,
    skills = skills_of(entry),
    can_do = entry.can_do,
    transport = entry.transport,
    dispatchable = entry.transport == "webhook" or entry.transport == "command",
    cost = entry.cost,
    approval = entry.approval,
    reply_mode = entry.reply and entry.reply.mode or nil,
  }
end

-- Two transports dispatch today: webhook (POST the payload) and command
-- (run a local command with the payload file). Naming the supported set
-- here keeps a typo from becoming a silent no-dispatch at ask time.
local SUPPORTED = { webhook = true, command = true }

local function validate(entry)
  if type(entry) ~= "table" then
    return fail("bad_entry", "catalog entry must be a table")
  end
  if type(entry.id) ~= "string" or entry.id == "" then
    return fail("bad_entry", "catalog entry needs a non-empty string id")
  end
  -- No transport is a valid advertise-only card: it lists and describes,
  -- and ask refuses it as not_dispatchable. A named transport must be one
  -- assay can dispatch (webhook or command); anything else is a typo, not
  -- a silent no-dispatch.
  if entry.transport ~= nil then
    if not SUPPORTED[entry.transport] then
      return fail(
        "unknown_transport",
        ("agent %s: transport %q is not supported (supported: webhook, command)"):format(
          entry.id,
          tostring(entry.transport)
        )
      )
    end
    if entry.transport == "webhook" and entry.url == nil and entry.url_from == nil then
      return fail("bad_entry", ("agent %s: webhook entry needs url or url_from"):format(entry.id))
    end
    if entry.transport == "command" and (type(entry.command) ~= "string" or entry.command == "") then
      return fail("bad_entry", ("agent %s: command entry needs a command string"):format(entry.id))
    end
  end
  return true
end

-- A config file returns { agents = { entry, ... } } or a bare list. Both
-- shapes are one loadfile away, so accept either and say which failed.
local function entries_of(decoded, path)
  if type(decoded) == "table" and type(decoded.agents) == "table" then
    return decoded.agents
  end
  if type(decoded) == "table" and type(decoded.card) == "table" then
    return { decoded.card }
  end
  -- One card file returns one card. A2A cards name the agent "name";
  -- entries name it "id". Accept either, plus a supportedInterfaces
  -- transport hint, so a published card loads without reshaping.
  if type(decoded) == "table" and (decoded.id ~= nil or decoded.name ~= nil) then
    if decoded.id == nil then
      decoded.id = decoded.name
    end
    if decoded.transport == nil and type(decoded.supportedInterfaces) == "table" then
      local first = decoded.supportedInterfaces[1]
      if type(first) == "table" and first.type ~= nil then
        decoded.transport = first.type
      elseif type(first) == "string" then
        decoded.transport = first
      end
    end
    return { decoded }
  end
  if type(decoded) == "table" and decoded[1] ~= nil then
    return decoded
  end
  return fail(
    "bad_config",
    ("catalog file %s must return { agents = { ... } } or a list of entries"):format(path)
  )
end

local function load_file(path)
  local fh, oerr = io.open(path, "r")
  if not fh then
    return fail("config_unreadable", ("cannot open catalog file %s: %s"):format(path, tostring(oerr)))
  end
  local src = fh:read("*a")
  fh:close()
  local chunk, cerr = load(src, "@" .. path)
  if not chunk then
    return fail("bad_config", ("catalog file %s does not parse: %s"):format(path, tostring(cerr)))
  end
  return entries_of(chunk(), path)
end

local M = {}

function M.default_dir()
  local from_env = env.get("ASSAY_AGENTS_DIR")
  if from_env and from_env ~= "" then
    return from_env
  end
  local home = env.get("HOME")
  if home and home ~= "" then
    return home .. "/.config/assay/agents.d"
  end
  return nil
end

function M.default_file()
  local from_env = env.get("ASSAY_AGENTS_FILE")
  if from_env and from_env ~= "" then
    return from_env
  end
  local home = env.get("HOME")
  if home and home ~= "" then
    return home .. "/.config/assay/agents.lua"
  end
  return nil
end

local function apply(cat, list, source)
  for _, entry in ipairs(list) do
    local ok, err = validate(entry)
    if not ok then
      return nil, err
    end
    cat.raw[entry.id] = entry
    cat.source[entry.id] = source
  end
  return true
end

local function session_list()
  local list = {}
  for _, entry in pairs(session) do
    list[#list + 1] = entry
  end
  table.sort(list, function(a, b) return a.id < b.id end)
  return list
end

-- Merge order, last wins per id: config file, card directory,
-- opts.entries, session registrations. An explicit opts.file must exist;
-- the default file and default card directory are optional, because a
-- catalog can come from opts.entries alone. The card directory is where
-- each agent maintains its own card file; sorted filenames keep any
-- duplicate-id override deterministic.
function M.load(opts)
  opts = opts or {}
  local cat = { raw = {}, source = {} }

  local path = opts.file or M.default_file()
  if path then
    local fh = io.open(path, "r")
    if fh then
      fh:close()
      local list, err = load_file(path)
      if not list then
        return nil, err
      end
      local ok, aerr = apply(cat, list, path)
      if not ok then
        return nil, aerr
      end
    elseif opts.file then
      return fail("config_unreadable", ("catalog file %s: no such file"):format(path))
    end
  end

  local dir = opts.dir or M.default_dir()
  if dir then
    local files = fs.glob(dir .. "/*.lua")
    table.sort(files)
    if opts.dir and #files == 0 then
      return fail("config_unreadable", ("catalog dir %s: no card files found"):format(dir))
    end
    for _, file in ipairs(files) do
      local list, err = load_file(file)
      if not list then
        return nil, err
      end
      local ok, aerr = apply(cat, list, file)
      if not ok then
        return nil, aerr
      end
    end
  end

  if opts.entries then
    if type(opts.entries) ~= "table" then
      return fail("bad_entry", "opts.entries must be a list of entries")
    end
    local ok, aerr = apply(cat, opts.entries, "opts.entries")
    if not ok then
      return nil, aerr
    end
  end

  local ok, serr = apply(cat, session_list(), "session")
  if not ok then
    return nil, serr
  end

  return cat
end

function M.register(entry)
  local ok, err = validate(entry)
  if not ok then
    return nil, err
  end
  session[entry.id] = entry
  return true
end

local function resolve_cat(cat)
  if cat then
    return cat
  end
  return M.load()
end

function M.get(cat, id)
  if id == nil and type(cat) == "string" then
    id, cat = cat, nil
  end
  local c, err = resolve_cat(cat)
  if not c then
    return nil, err
  end
  local entry = c.raw[id]
  if not entry then
    return fail("unknown_agent", ("no catalog entry named %q"):format(tostring(id)))
  end
  return entry
end

function M.list(cat)
  local c, err = resolve_cat(cat)
  if not c then
    return nil, err
  end
  local ids = {}
  for id in pairs(c.raw) do
    ids[#ids + 1] = id
  end
  table.sort(ids)
  local out = {}
  for _, id in ipairs(ids) do
    out[#out + 1] = public(c.raw[id])
  end
  return out
end

function M.describe(cat, id)
  local entry, err = M.get(cat, id)
  if not entry then
    return nil, err
  end
  return public(entry)
end

-- The A2A-shaped view of one entry. Carries advertised interface facts
-- only: no secret references, no resolved values, no literal URL unless
-- the entry itself carries a plain (non-reference) url string.
function M.card(cat, id)
  if id == nil and type(cat) == "string" then
    id, cat = cat, nil
  end
  local entry, err = M.get(cat, id)
  if not entry then
    return nil, err
  end
  local pub = public(entry)
  local interfaces = {}
  if entry.transport ~= nil then
    local iface = { type = entry.transport }
    if type(entry.url) == "string" then
      iface.url = entry.url
    end
    interfaces[1] = iface
  end
  return {
    name = entry.id,
    description = entry.description,
    version = entry.version or "0.0.0",
    skills = pub.skills,
    capabilities = { dispatchable = pub.dispatchable, transport = entry.transport },
    supportedInterfaces = interfaces,
    extensions = { cost = entry.cost, approval = entry.approval, reply_mode = pub.reply_mode },
  }
end

-- Exported for assay.agents.ask so both modules validate identically.
M.validate = validate
M.public = public

return M

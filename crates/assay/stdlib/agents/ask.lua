--- @module assay.agents.ask
--- @description Ask a catalog agent and read its reply. Two transports dispatch: webhook resolves the URL and any bearer token from references (environment, file, or Vault/OpenBao) and POSTs JSON {agent, request, why, reply_path}; command writes that JSON to a request file and runs the entry's command string with {request_file} and {reply_path} placeholders substituted (shell-quoted). Both hand back the reply by the entry's mode (sync body/stdout, or a file the agent writes).
--- @category saas
--- @keywords agents, ask, webhook, reply, grokbot, dispatch, bearer, vault, openbao, ref
--- @quickref M.ask(id_or_entry, opts, catalog?) -> {status, reply_path?, reply?} | nil, err | opts.request required; opts.agent names the caller; opts.reply_path overrides the file-mode default; opts.wait (seconds) polls a file-mode reply before returning
--- @quickref M.reply({path}) -> content | nil, err | Read a reply file at an explicit path, usually the reply_path an earlier ask returned
--- @quickref M.resolve_ref(ref) -> string | nil, err | Resolve one secret reference: a literal string, {literal = s}, {env = "VAR"}, {file = "/path"}, or {vault = {addr?, token_file|token_env|token?, mount, path}, field = "name"}

local catalog = require("assay.agents.catalog")

local ERR = { __tostring = function(e) return "agents.ask: " .. e.message end }

local function fail(code, message, extra)
  local e = { code = code, message = message }
  if extra then
    for k, v in pairs(extra) do
      e[k] = v
    end
  end
  return nil, setmetatable(e, ERR)
end

-- Vault reads cache per ask-resolution run inside one VM, keyed by
-- addr+mount+path, so a url and a token from the same secret cost one GET.
local vault_cache = {}

local function read_file(path)
  local fh = io.open(path, "r")
  if not fh then
    return nil
  end
  local content = fh:read("*a")
  fh:close()
  return content
end

local function trimmed(content)
  return content:gsub("^%s+", ""):gsub("%s+$", "")
end

local function shell_quote(s)
  return "'" .. tostring(s):gsub("'", [['\'']]) .. "'"
end

local function write_file(path, content)
  local fh = io.open(path, "w")
  if not fh then
    return false
  end
  fh:write(content)
  fh:close()
  return true
end

local function resolve_vault(v, field)
  local cache_key = table.concat({ v.addr or "", v.mount or "", v.path or "" }, "\0")
  local data = vault_cache[cache_key]
  if not data then
    local addr = v.addr or env.get("ASSAY_OPENBAO_ADDR") or env.get("VAULT_ADDR") or "http://127.0.0.1:8200"
    addr = addr:gsub("/+$", "")
    local token = v.token
    if not token and v.token_env then
      token = env.get(v.token_env)
    end
    if not token then
      local token_file = not env.isolated and (v.token_file or env.get("ASSAY_OPENBAO_TOKEN_FILE"))
      if token_file then
        local raw = read_file(token_file)
        if raw then
          token = trimmed(raw)
        end
      end
    end
    if not token then
      token = env.get("ASSAY_OPENBAO_TOKEN") or env.get("VAULT_TOKEN") or env.get("OPENBAO_TOKEN")
    end
    if not token or token == "" then
      return fail("secret_ref_unresolved", "vault reference has no token (token, token_env, token_file, or ASSAY_OPENBAO_TOKEN)")
    end
    local openbao = require("assay.openbao")
    local client = openbao.client(addr, token)
    local ok, secret = pcall(function() return client.kv:get(v.mount, v.path) end)
    if not ok or not secret then
      return fail("secret_not_found", ("vault secret %s/%s not readable at %s"):format(tostring(v.mount), tostring(v.path), addr))
    end
    data = secret
    vault_cache[cache_key] = data
  end
  -- assay.openbao kv:get returns the KV envelope ({data = fields}); accept
  -- a bare fields table too so other Vault clients resolve the same way.
  local value = data[field]
  if value == nil and type(data.data) == "table" then
    value = data.data[field]
  end
  if value == nil then
    return fail("secret_field_missing", ("vault secret %s/%s has no field %q"):format(tostring(v.mount), tostring(v.path), tostring(field)))
  end
  return value
end

local function resolve_ref(ref)
  if type(ref) == "string" then
    return ref
  end
  if type(ref) ~= "table" then
    return fail("bad_ref", "secret reference must be a string or a table")
  end
  if ref.literal ~= nil then
    return ref.literal
  end
  if ref.env then
    local value = env.get(ref.env)
    if value == nil or value == "" then
      return fail("secret_ref_unresolved", ("environment variable %s is not set"):format(ref.env))
    end
    return value
  end
  if ref.file then
    local raw = read_file(ref.file)
    if raw == nil then
      return fail("secret_ref_unresolved", ("secret file %s is not readable"):format(ref.file))
    end
    return trimmed(raw)
  end
  if ref.vault then
    return resolve_vault(ref.vault, ref.field or ref.vault.field)
  end
  return fail("bad_ref", "secret reference needs one of literal, env, file, or vault")
end

local function slug(s)
  local out = tostring(s):gsub("[^%w%._%-]", "-"):gsub("^-+", ""):gsub("-+$", "")
  if out == "" then
    return "agent"
  end
  return out
end

local function auth_header(entry)
  local auth = entry.auth
  if not auth then
    return nil
  end
  if auth.type ~= "bearer" then
    return fail("unknown_auth", ("agent %s: auth type %q is not supported (supported: bearer)"):format(entry.id, tostring(auth.type)))
  end
  local ref = auth.token_from
  if not ref and auth.token_env then
    ref = { env = auth.token_env }
  end
  if not ref and auth.token ~= nil then
    ref = { literal = auth.token }
  end
  if not ref then
    return fail("bad_entry", ("agent %s: bearer auth needs token_from, token_env, or token"):format(entry.id))
  end
  local token, err = resolve_ref(ref)
  if not token then
    return nil, err
  end
  return "Bearer " .. token
end

local M = {}

-- Dispatch one ask. A string target resolves through the catalog; a table
-- target is a raw entry (validated the same way). The request body is
-- untrusted caller data by contract: entry body_extra merges first, then
-- the core keys agent/request/why/reply_path overwrite, so an entry can
-- add fields but never forge the caller identity.
function M.ask(target, opts, cat)
  opts = opts or {}
  if type(opts.request) ~= "string" or opts.request == "" then
    return fail("missing_request", "ask needs opts.request (what the agent should do or find out)")
  end

  local entry
  if type(target) == "table" then
    local ok, err = catalog.validate(target)
    if not ok then
      return nil, err
    end
    entry = target
  else
    local found, err = catalog.get(cat, target)
    if not found then
      return nil, err
    end
    entry = found
  end

  if entry.transport ~= "webhook" and entry.transport ~= "command" then
    return fail(
      "not_dispatchable",
      ("agent %s is advertise-only (no dispatch transport)"):format(entry.id)
    )
  end

  local caller = opts.agent or entry.agent_default or "assay"
  local reply_cfg = entry.reply or {}
  local reply_path = opts.reply_path
  if reply_cfg.mode == "file" and not reply_path then
    if not reply_cfg.dir then
      return fail("bad_reply_config", ("agent %s: file reply mode needs reply.dir"):format(entry.id))
    end
    reply_path = ("%s/%s-%s.md"):format(reply_cfg.dir, slug(caller), os.date("%Y%m%d-%H%M%S"))
  end

  local body = {}
  if type(entry.body_extra) == "table" then
    for k, v in pairs(entry.body_extra) do
      body[k] = v
    end
  end
  body.agent = caller
  body.request = opts.request
  body.why = opts.why or ""
  body.reply_path = reply_path

  local result
  if entry.transport == "webhook" then
    local url, uerr = resolve_ref(entry.url_from or entry.url)
    if not url then
      return nil, uerr
    end

    local headers = { ["Content-Type"] = "application/json" }
    local authorization, aerr = auth_header(entry)
    if not authorization and aerr then
      return nil, aerr
    end
    if authorization then
      headers.Authorization = authorization
    end

    local ok, resp = pcall(function() return http.post(url, body, { headers = headers }) end)
    if not ok then
      return fail("http_error", ("agent %s: POST failed: %s"):format(entry.id, tostring(resp)))
    end
    if resp.status < 200 or resp.status >= 300 then
      return fail(
        "http_status",
        ("agent %s: webhook answered HTTP %d"):format(entry.id, resp.status),
        { status = resp.status }
      )
    end

    result = { status = resp.status, agent = entry.id, reply_path = reply_path }
    if reply_cfg.mode == "sync" then
      result.reply = resp.body
    end
  else
    -- Command transport: the payload goes to a request file (the same JSON
    -- a webhook would POST), and the entry's command runs with the file
    -- and reply paths substituted, shell-quoted. Sync replies read stdout;
    -- file replies are read by the poll below.
    -- A command runs with the logins of the host.
    if env.isolated then
      return fail("command_unavailable", "command transport is off: host credentials are off for this VM")
    end
    if shell == nil or shell.exec == nil then
      return fail(
        "command_unavailable",
        ("agent %s: command transport needs shell.exec, not available in this runtime"):format(entry.id)
      )
    end
    local req_dir = entry.request_dir or reply_cfg.dir or "/tmp"
    local request_path = ("%s/%s-%s-request-%s.json"):format(
      req_dir,
      slug(caller),
      slug(entry.id),
      os.date("%Y%m%d-%H%M%S")
    )
    local payload_ok, payload = pcall(json.encode, body)
    if not payload_ok or type(payload) ~= "string" then
      return fail("bad_payload", ("agent %s: could not serialize the request payload"):format(entry.id))
    end
    if not write_file(request_path, payload) then
      return fail(
        "request_write_failed",
        ("agent %s: could not write request file %s"):format(entry.id, request_path)
      )
    end
    local cmd = entry.command
    cmd = cmd:gsub("{request_file}", function() return shell_quote(request_path) end)
    cmd = cmd:gsub("{reply_path}", function() return shell_quote(reply_path or "") end)
    local timeout = opts.timeout or entry.timeout or 600
    local ok, r = pcall(function() return shell.exec(cmd, { timeout = timeout }) end)
    if not ok or type(r) ~= "table" then
      return fail("command_error", ("agent %s: command failed to run: %s"):format(entry.id, tostring(r)))
    end
    if r.status ~= 0 then
      return fail(
        "command_error",
        ("agent %s: command exited %s: %s"):format(entry.id, tostring(r.status), tostring(r.stderr or ""):sub(1, 300)),
        { status = r.status }
      )
    end

    result = { status = r.status, agent = entry.id, reply_path = reply_path }
    if reply_cfg.mode == "sync" then
      result.reply = r.stdout
    end
  end
  if reply_cfg.mode == "file" and opts.wait and opts.wait > 0 then
    local deadline = time() + opts.wait
    while time() < deadline do
      local content = read_file(reply_path)
      if content and content ~= "" then
        result.reply = content
        break
      end
      sleep(1)
    end
  end
  return result
end

-- Phase one reads an explicit path. The path normally comes from the
-- reply_path an ask returned, so no directory scan is needed here.
function M.reply(opts)
  opts = opts or {}
  local path = opts.path or opts.reply_path
  if not path then
    return fail("missing_path", "reply needs opts.path (usually the reply_path returned by ask)")
  end
  local content = read_file(path)
  if content == nil then
    return fail("reply_not_found", ("reply file %s is not readable yet"):format(path), { path = path })
  end
  return content
end

M.resolve_ref = resolve_ref

return M

--- @module assay.url
--- @description Pure-Lua URL helpers. RFC 3986 percent-encoding plus form-encoded body builder.
--- @category core
--- @keywords url, urlencode, percent-encode, form, query, encode, decode, www-form-urlencoded
--- @quickref url.encode(s) -> string | RFC 3986 percent-encode a string (space -> %20)
--- @quickref url.encode_form(t) -> string | Build application/x-www-form-urlencoded body
--- @quickref url.decode(s) -> string | Inverse of encode (also turns '+' into space)
--- @quickref url.segment(v) -> string | Encode one path segment; refuses nil, "", "." and ".."
--- @quickref url.id(v) -> string | Format a numeric id; refuses all but whole positive numbers
--- @quickref url.path(s) -> string | Encode a "/"-separated path; refuses "." and ".." parts
--- @quickref url.strip(value, names) -> value | Remove keys at every depth; "a.b" removes b inside a
--- @quickref url.strip_body(body, names) -> string | strip for a reply held as text
--- @quickref url.only_keys(t, words, label) -> t | Refuse option keys outside a space-separated list

local M = {}

local function is_unreserved(b)
  return (b >= 0x30 and b <= 0x39) -- 0-9
      or (b >= 0x41 and b <= 0x5A) -- A-Z
      or (b >= 0x61 and b <= 0x7A) -- a-z
      or b == 0x2D -- -
      or b == 0x5F -- _
      or b == 0x2E -- .
      or b == 0x7E -- ~
end

function M.encode(s)
  if s == nil then return "" end
  s = tostring(s)
  local out = {}
  for i = 1, #s do
    local b = string.byte(s, i)
    if is_unreserved(b) then
      out[#out + 1] = string.char(b)
    else
      out[#out + 1] = string.format("%%%02X", b)
    end
  end
  return table.concat(out)
end

-- "." stays unencoded, so a dot segment would move up the path.
function M.segment(v)
  local kind = type(v)
  if (kind ~= "string" and kind ~= "number") or v == "" or v == "." or v == ".." then
    error("url.segment: invalid path segment " .. (kind == "string" and ("'" .. v .. "'") or kind))
  end
  return M.encode(v)
end

function M.id(v)
  local n = v
  if type(v) == "string" and v:match("^%d+$") then n = tonumber(v) end
  -- 2^53: beyond it a float no longer names one integer.
  if math.type(n) == "float" and n < 2 ^ 53 then n = math.tointeger(n) end
  if math.type(n) ~= "integer" or n < 1 then
    error("url.id: expected a whole positive number, got " .. tostring(v))
  end
  return string.format("%d", n)
end

function M.path(v)
  if type(v) ~= "string" or v == "" then error("url.path: invalid path") end
  local parts = {}
  for part in (v .. "/"):gmatch("([^/]*)/") do
    parts[#parts + 1] = part == "" and "" or M.segment(part)
  end
  return table.concat(parts, "/")
end

-- Vendor replies carry secrets at depths that vary by endpoint.
function M.strip(value, names)
  local drop = {}
  for name in names:gmatch("%S+") do drop[name] = true end
  local function walk(node, parent)
    if type(node) ~= "table" then return end
    for key, child in pairs(node) do
      if drop[key] or (parent and drop[parent .. "." .. tostring(key)]) then
        node[key] = nil
      else
        walk(child, key)
      end
    end
  end
  walk(value)
  return value
end

-- `strip` for a reply that may not be JSON, such as an error body.
function M.strip_body(body, names)
  local ok, doc = pcall(json.parse, body or "")
  if not ok or type(doc) ~= "table" then return body or "" end
  return json.encode(M.strip(doc, names))
end

-- `key[]` and `not[key]` spell an array and a negated filter of `key`.
function M.only_keys(given, words, label)
  if given == nil then return nil end
  if type(given) ~= "table" then error(label .. ": options must be a table") end
  local allowed = {}
  for word in words:gmatch("%S+") do allowed[word] = true end
  for key in pairs(given) do
    local name = type(key) == "string" and key:gsub("%[%]$", "")
    if not (name and allowed[name:match("^not%[([%w_]+)%]$") or name]) then
      error(label .. ": unknown option '" .. tostring(key) .. "'")
    end
  end
  return given
end

local function stringify(v)
  if type(v) == "table" then error("url.encode_form: a value is a table") end
  if type(v) == "boolean" then
    return v and "true" or "false"
  end
  return tostring(v)
end

function M.encode_form(t)
  if t == nil then return "" end
  if type(t) ~= "table" then
    error("url.encode_form: expected table, got " .. type(t))
  end
  local keys = {}
  for k, _ in pairs(t) do
    keys[#keys + 1] = k
  end
  table.sort(keys, function(a, b) return tostring(a) < tostring(b) end)
  local parts = {}
  for _, k in ipairs(keys) do
    parts[#parts + 1] = M.encode(stringify(k)) .. "=" .. M.encode(stringify(t[k]))
  end
  return table.concat(parts, "&")
end

function M.decode(s)
  if s == nil then return "" end
  s = tostring(s)
  s = s:gsub("+", " ")
  s = s:gsub("%%(%x%x)", function(hex)
    return string.char(tonumber(hex, 16))
  end)
  return s
end

return M

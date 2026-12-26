--- @module assay.uploadpost
--- @description Upload-Post social publishing — profiles, video, photo and text posts from media URLs, scheduling, per-platform upload status, history, analytics, comments and best times. Publishing is never retried.
--- @category saas
--- @icon share-2
--- @keywords uploadpost, upload-post, social, publish, post, video, photo, schedule, queue, tiktok, instagram, youtube, linkedin, facebook, pinterest, analytics
--- @quickref M.client(opts?) -> c | Key via opts.api_key or UPLOAD_POST_API_KEY; base_url overridable (https, or loopback http); methods raise {outcome, status, message}
--- @quickref c:me() -> account | Plan and monthly upload allowance
--- @quickref c:profiles() -> [profile], body | Every profile under the key
--- @quickref c:profile(username) -> profile | One profile and its connected accounts
--- @quickref c:create_profile(username, opts?) -> profile | opts.display_name
--- @quickref c:delete_profile(username) -> body | Deletes the profile and its social connections
--- @quickref c:connect_link(username, opts?) -> {access_url, duration} | Page where a person connects their social accounts
--- @quickref scheduling -> post.scheduled_date, post.timezone or post.queue | The only safe way; an unknown name in options is sent as given, so a misspelt schedule the module cannot recognise may publish at once
--- @quickref c:publish_video(post) -> receipt | PUBLIC: post.profile, platforms, video URL; asynchronous; never retried
--- @quickref c:publish_photos(post) -> receipt | PUBLIC: post.profile, platforms, photos URL list
--- @quickref c:publish_text(post) -> receipt | PUBLIC: post.profile, platforms, title is the text
--- @quickref c:status(ref) -> upload | One read by request_id, or {job_id = ...}; per-platform results
--- @quickref c:await(ref, opts?) -> upload | Poll until completed, failed or retryable, or the attempt budget runs out
--- @quickref c:history(opts?) -> body | Past uploads, one row per platform
--- @quickref c:scheduled_posts(opts?) -> [job], body | Pending scheduled posts
--- @quickref c:scheduled_post(job_id) -> job | One scheduled post
--- @quickref c:edit_scheduled(job_id, changes) -> body | PUBLIC: changes what will be published
--- @quickref c:cancel_scheduled(job_id) -> body | Cancel a scheduled post
--- @quickref c:analytics(profile, platforms, opts?) -> body | Metrics keyed by platform
--- @quickref c:comments(profile, platform, opts) -> body | Comments on one post; opts.post_id or opts.post_url
--- @quickref c:best_times(profile, platform, opts?) -> body | Best hours to publish
--- @quickref c:facebook_pages(profile?) -> [page] | Ids for facebook_page_id
--- @quickref c:linkedin_pages(profile?) -> [page] | Ids for target_linkedin_page_id
--- @quickref c:pinterest_boards(profile?) -> [board], body | Ids for pinterest_board_id

local M = {}

local url = require("assay.url")

-- `retryable` is a stopped request: at least one platform failed and nothing is
-- still running, so waiting longer changes nothing.
local TERMINAL = { completed = true, failed = true, retryable = true }

-- States that wait on a person, or will never produce a job. Polling stops but
-- the upload is not reported as finished.
local HALTED = { pending_approval = true, draft = true, rejected = true, withdrawn = true, expired = true }

local DEFAULT_POLL_MS = 10000
local DEFAULT_ATTEMPTS = 60
local MAX_DETAIL = 500

local POST_KEYS = {
  profile = true, platforms = true, title = true, description = true, caption = true,
  scheduled_date = true, timezone = true, queue = true, first_comment = true,
  external_id = true, request_id = true, idempotency_key = true, options = true,
}

-- Fields this module sets or reads itself. In `options` they would be sent to
-- the vendor as unknown fields, or redirect a post, without doing what the
-- post field of the same name does.
local RESERVED = {
  user = true, platform = true, ["platform[]"] = true, video = true, photos = true,
  ["photos[]"] = true, add_to_queue = true, async_upload = true,
}
for k in pairs(POST_KEYS) do RESERVED[k] = true end

-- An option the vendor does not know is ignored, so a misspelt schedule would
-- publish at once. These are the documented options that do schedule.
local SCHEDULING_OPTIONS = {
  mastodon_scheduled_at = true, gbp_scheduled_time = true, youtube_publish_at = true,
}
local SCHEDULE_LIKE = { "schedul", "queue", "publishat", "publishdate", "postat", "timezone" }

local EDIT_KEYS = {
  scheduled_date = true, title = true, caption = true, timezone = true,
  platform_content = true, fields = true, cover_image_base64 = true, remove_cover = true,
}

local UNKNOWN_POST = " — the post may have been accepted; check status, history or the account before"
  .. " trying again"
local UNKNOWN_KEYED_POST = " — the post may have been accepted; check status or history, or repeat with"
  .. " the SAME idempotency_key, before sending it again"
local UNKNOWN_SCHEDULE = " — outcome unknown; read the scheduled post to see whether it changed"
local UNKNOWN_CHANGE = " — outcome unknown; read the profile to see whether it changed"

-- Statuses that say the vendor turned the request down. Anything else, 408 and
-- 409 included (the first request may still be running), leaves it unknown.
local REFUSED = {
  [400] = true, [401] = true, [402] = true, [403] = true, [404] = true, [405] = true,
  [406] = true, [410] = true, [413] = true, [415] = true, [422] = true, [429] = true,
}

local ERR = { __tostring = function(e) return e.message end }

-- `outcome` is "not_sent", "refused" or "unknown".
local function fail(outcome, message, extra)
  local e = { outcome = outcome, message = "uploadpost: " .. message }
  for k, v in pairs(extra or {}) do e[k] = v end
  error(setmetatable(e, ERR), 0)
end

local function invalid(message) fail("not_sent", message) end

local function trim(s) return (tostring(s or ""):gsub("^%s+", ""):gsub("%s+$", "")) end

local function required(value, name)
  if type(value) ~= "string" or trim(value) == "" then
    invalid(name .. " is required")
  end
  return value
end

local function segment(value, name)
  required(value, name)
  if value == "." or value == ".." or value:find("[/\\]") then
    invalid(name .. " is not a single path segment")
  end
  return url.encode(value)
end

local function string_list(value, name)
  if type(value) ~= "table" or #value == 0 then
    invalid(name .. " needs a non-empty list")
  end
  for _, v in ipairs(value) do required(v, name .. " entry") end
  return value
end

local function platform_list(value)
  for _, v in ipairs(string_list(value, "platforms")) do
    if v:find(",", 1, true) then invalid("platforms entry may not contain a comma") end
  end
  return value
end

-- The key travels in a header, so plain HTTP is only for a server on this host.
local function checked_base(base_url)
  required(base_url, "base_url")
  if base_url:match("^https://") then return (base_url:gsub("/+$", "")) end
  local host = (base_url:match("^http://([^/?#]*)") or ""):gsub(":%d+$", "")
  if host == "localhost" or host == "[::1]" or host:match("^127%.%d+%.%d+%.%d+$") then
    return (base_url:gsub("/+$", ""))
  end
  invalid("base_url must be https (http is allowed for loopback only)")
end

local function media_url(value, name)
  required(value, name)
  if not value:match("^https?://") then
    invalid(name .. " must be an http(s) URL; files cannot be sent")
  end
  return value
end

local function query(params)
  if next(params) == nil then return "" end
  return "?" .. url.encode_form(params)
end

local function pick(o, keys)
  local out = {}
  for _, k in ipairs(keys) do out[k] = o[k] end
  return out
end

local function redact(text, secret)
  local from = 1
  while true do
    local i, j = text:find(secret, from, true)
    if not i then return text end
    text = text:sub(1, i - 1) .. "[redacted]" .. text:sub(j + 1)
    from = i + #"[redacted]"
  end
end

local function redact_all(value, secret)
  if type(value) == "string" then return redact(value, secret) end
  if type(value) ~= "table" then return value end
  local renamed = {}
  for k, v in pairs(value) do
    value[k] = redact_all(v, secret)
    if type(k) == "string" and k:find(secret, 1, true) then renamed[#renamed + 1] = k end
  end
  for _, k in ipairs(renamed) do
    value[redact(k, secret)], value[k] = value[k], nil
  end
  return value
end

local function error_detail(resp)
  local ok, body = pcall(json.parse, resp.body or "")
  if ok and type(body) == "table" then
    local parts = {}
    for _, k in ipairs({ "error_code", "message", "error" }) do
      if type(body[k]) == "string" then parts[#parts + 1] = body[k] end
    end
    if #parts > 0 then return table.concat(parts, ": ") end
  end
  return resp.body or ""
end

local function refusal(where, resp, key)
  local status = resp.status
  local what = "HTTP " .. status
  if status == 401 then
    what = "rejected the key (HTTP 401)"
  elseif status == 403 then
    what = "refused: key, plan or permission (HTTP 403)"
  elseif status == 402 then
    what = "refused for billing reasons (HTTP 402)"
  elseif status == 429 then
    what = "rate or plan limit reached (HTTP 429)"
    local wait = (resp.headers or {})["retry-after"]
    if wait then what = what .. ", retry after " .. wait .. "s" end
  end
  local message = where .. " " .. what
  -- Redact before truncating, or a cut through the key would leave part of it.
  local detail = redact(error_detail(resp), key):sub(1, MAX_DETAIL)
  if detail ~= "" then message = message .. ": " .. detail end
  return message
end

local function transport(key, base_url)
  -- A followed redirect would send a second request: a second post, or the key
  -- and body to a host the caller never named.
  local client = http.client({ follow_redirects = false })

  -- `o.unknown` is set on calls that change something: the advice to give when
  -- it cannot be told whether they did.
  local function send(method, path, o)
    o = o or {}
    local where = method:upper() .. " " .. path
    local headers = { Authorization = "Apikey " .. key, Accept = "application/json" }
    for k, v in pairs(o.headers or {}) do headers[k] = v end
    local target = base_url .. path .. query(o.query or {})
    local sent, resp
    if method == "get" then
      sent, resp = pcall(client.get, client, target, { headers = headers })
    elseif method == "delete" then
      sent, resp = pcall(client.delete, client, target, { headers = headers, body = o.body })
    else
      sent, resp = pcall(client[method], client, target, o.body, { headers = headers })
    end
    local advice = o.unknown or ""
    local function broke(message, extra)
      extra.request_id = extra.request_id or o.request_id
      fail(extra.outcome, message .. (extra.outcome == "unknown" and advice or ""), extra)
    end
    if not sent then
      -- The rest of a runtime error is a stack trace with local script paths.
      local reason = tostring(resp):match("^[^\r\n]*")
      -- The read-only gate raises before the request is built.
      local gated = reason:gsub("^runtime error: ", ""):find("^readonly: http%.%a+ blocked")
      broke(where .. " did not complete: " .. redact(reason, key),
        { outcome = gated and "not_sent" or "unknown" })
    end
    local status = resp.status
    if status < 200 or status > 299 then
      local outcome = REFUSED[status] and "refused" or "unknown"
      broke(refusal(where, resp, key), { outcome = outcome, status = status })
    end
    local ok, body = pcall(json.parse, resp.body or "")
    if not ok or type(body) ~= "table" then
      broke(where .. " returned unparseable JSON", { outcome = "unknown", status = status })
    end
    return redact_all(body, key), status
  end
  return send
end

local function platform_results(results)
  local out = {}
  if type(results) ~= "table" then return out end
  local function add(name, r)
    if type(r) ~= "table" then
      out[#out + 1] = { platform = name or "unknown", success = false, value = r }
      return
    end
    local entry = {}
    for k, v in pairs(r) do entry[k] = v end
    entry.platform = entry.platform or name
    entry.success = r.success == true
    entry.url = entry.url or r.post_url
    entry.post_id = entry.post_id or r.platform_post_id
    entry.error = entry.error or r.error_message
    out[#out + 1] = entry
  end
  if #results > 0 then
    for _, r in ipairs(results) do add(nil, r) end
  else
    local names = {}
    for name in pairs(results) do names[#names + 1] = name end
    table.sort(names)
    for _, name in ipairs(names) do add(name, results[name]) end
  end
  return out
end

local function to_upload(body, ref)
  local status = tostring(body.status or "")
  local platforms = platform_results(body.results)
  local terminated = TERMINAL[status] == true
  local ok, failed = {}, {}
  for _, p in ipairs(platforms) do
    -- A platform still queued can already say success = true.
    if terminated then
      local list = p.success and ok or failed
      list[#list + 1] = p.platform
    end
  end
  local total = tonumber(body.total)
  local every = #platforms > 0 and #ok == #platforms and (total == nil or #ok >= total)
  local outcome = "unfinished"
  if terminated then
    if status == "completed" and every then
      outcome = "succeeded"
    elseif #ok > 0 then
      outcome = "partial"
    else
      outcome = "failed"
    end
  end
  return {
    request_id = body.request_id or ref.request_id,
    job_id = body.job_id or ref.job_id,
    status = status,
    terminated = terminated,
    halted = HALTED[status] == true,
    outcome = outcome,
    succeeded = outcome == "succeeded",
    completed = body.completed,
    total = body.total,
    platforms = platforms,
    succeeded_platforms = ok,
    failed_platforms = failed,
    message = body.message,
    raw = body,
  }
end

local function upload_ref(ref)
  if type(ref) == "string" then ref = { request_id = ref } end
  if type(ref) ~= "table" then invalid("request_id or {job_id = ...} is required") end
  if ref.job_id then return { job_id = required(ref.job_id, "job_id") } end
  return { request_id = required(ref.request_id, "request_id") }
end

local function looks_like_schedule(name)
  if SCHEDULING_OPTIONS[name] then return false end
  local plain = tostring(name):lower():gsub("[_%-]", "")
  for _, part in ipairs(SCHEDULE_LIKE) do
    if plain:find(part, 1, true) then return true end
  end
  return false
end

local function post_body(post)
  if type(post) ~= "table" then invalid("post must be a table") end
  -- A misspelt scheduling field would otherwise publish immediately.
  for k in pairs(post) do
    if not POST_KEYS[k] then invalid("unknown post field " .. tostring(k)) end
  end
  if post.queue and post.scheduled_date then
    invalid("queue and scheduled_date cannot be used together")
  end
  if post.options ~= nil and type(post.options) ~= "table" then invalid("options must be a table") end
  local body = {}
  for k, v in pairs(post.options or {}) do
    if RESERVED[k] then
      invalid("options." .. k .. " is set by the module; use the post field")
    end
    if looks_like_schedule(k) then
      invalid("options." .. tostring(k) .. " looks like scheduling; use scheduled_date, timezone or queue")
    end
    body[k] = v
  end
  body.user = required(post.profile, "profile")
  body.platform = platform_list(post.platforms)
  for _, k in ipairs({
    "title", "description", "caption", "scheduled_date", "timezone", "first_comment",
    "external_id", "request_id",
  }) do
    if post[k] ~= nil then body[k] = required(post[k], k) end
  end
  if post.queue then body.add_to_queue = true end
  body.async_upload = true
  return body
end

local function to_receipt(data)
  local platforms = platform_results(data.results)
  if not (data.request_id or data.job_id or data.approval_id or #platforms > 0) then
    error("returned no request, job or approval id", 0)
  end
  local state = "accepted"
  if data.pending_approval then
    state = "pending_approval"
  elseif data.job_id and (data.scheduled_date or data.queued or data.queue_slot) then
    state = "scheduled"
  elseif #platforms > 0 then
    state = "finished"
  end
  return {
    state = state,
    request_id = data.request_id,
    job_id = data.job_id,
    approval_id = data.approval_id,
    scheduled_date = data.scheduled_date,
    total_platforms = data.total_platforms,
    idempotent_replay = data.idempotent_replay == true,
    platforms = platforms,
    raw = data,
  }
end

local function add_account(c, send)
  function c:me()
    return (send("get", "/uploadposts/me"))
  end

  function c:profiles()
    local body = send("get", "/uploadposts/users")
    return body.profiles or {}, body
  end

  function c:profile(username)
    local body = send("get", "/uploadposts/users/" .. segment(username, "username"))
    return body.profile
  end

  function c:create_profile(username, o)
    local input = { username = required(username, "username"), display_name = (o or {}).display_name }
    return send("post", "/uploadposts/users", { body = input, unknown = UNKNOWN_CHANGE }).profile
  end

  function c:delete_profile(username)
    local input = { username = required(username, "username") }
    return (send("delete", "/uploadposts/users", { body = input, unknown = UNKNOWN_CHANGE }))
  end

  --- Without `preserve_settings = true` the vendor clears every saved
  --- connect-page setting this call does not send.
  function c:connect_link(username, o)
    local input = {}
    for k, v in pairs(o or {}) do input[k] = v end
    input.username = required(username, "username")
    return (send("post", "/uploadposts/users/generate-jwt", { body = input, unknown = UNKNOWN_CHANGE }))
  end
end

local function add_publishing(c, send)
  -- One request per call, whatever happens: a second send can post twice.
  local function publish(path, post, body)
    local headers = {}
    if post.idempotency_key ~= nil then
      headers["Idempotency-Key"] = required(post.idempotency_key, "idempotency_key")
    end
    -- Repeating is only safe when this request already carried a key.
    local advice = post.idempotency_key ~= nil and UNKNOWN_KEYED_POST or UNKNOWN_POST
    local data, status = send("post", path, {
      body = body, headers = headers, unknown = advice, request_id = body.request_id,
    })
    -- The vendor took the request, so nothing from here on may lose its id.
    local ok, receipt = pcall(to_receipt, data)
    if not ok then
      fail("unknown", "POST " .. path .. " " .. tostring(receipt) .. advice, {
        status = status, request_id = data.request_id or body.request_id, job_id = data.job_id,
      })
    end
    return receipt
  end

  local function split(post, media)
    if type(post) ~= "table" then invalid("post must be a table") end
    local rest = {}
    for k, v in pairs(post) do
      if k ~= media then rest[k] = v end
    end
    return post[media], rest
  end

  function c:publish_video(post)
    local video, rest = split(post, "video")
    local body = post_body(rest)
    body.video = media_url(video, "video")
    return publish("/upload", rest, body)
  end

  function c:publish_photos(post)
    local photos, rest = split(post, "photos")
    local body = post_body(rest)
    for _, v in ipairs(string_list(photos, "photos")) do media_url(v, "photos entry") end
    body.photos = photos
    return publish("/upload_photos", rest, body)
  end

  function c:publish_text(post)
    local body = post_body(post)
    required(body.title, "title")
    return publish("/upload_text", post, body)
  end
end

local function add_status(c, send)
  function c:status(ref)
    local wanted = upload_ref(ref)
    return to_upload((send("get", "/uploadposts/status", { query = wanted })), wanted)
  end

  --- A read that fails costs an attempt; the last upload seen comes back with
  --- `terminated = false` and `poll_error` when the budget runs out.
  function c:await(ref, o)
    o = o or {}
    local wanted = upload_ref(ref)
    local attempts = o.attempts or DEFAULT_ATTEMPTS
    local interval = (o.poll_ms or DEFAULT_POLL_MS) / 1000
    local upload = to_upload({}, wanted)
    local poll_error
    for i = 1, attempts do
      local read, again = pcall(self.status, self, wanted)
      if read then
        upload = again
        if upload.terminated or upload.halted then return upload end
      else
        poll_error = tostring(again)
        local code = type(again) == "table" and again.status
        if code == 401 or code == 403 then break end
      end
      if i < attempts and interval > 0 then sleep(interval) end
    end
    upload.poll_error = poll_error
    return upload
  end

  function c:history(o)
    o = o or {}
    local params = pick(o, {
      "page", "limit", "platform", "status", "request_id", "job_id", "external_id", "start", "end",
    })
    params.profile_username = o.profile
    return (send("get", "/uploadposts/history", { query = params }))
  end
end

local function add_schedule(c, send)
  local function job_path(job_id)
    return "/uploadposts/schedule/" .. segment(job_id, "job_id")
  end

  function c:scheduled_posts(o)
    o = o or {}
    local params = pick(o, { "from", "to", "limit", "offset" })
    params.profile_username = o.profile
    local body = send("get", "/uploadposts/schedule", { query = params })
    return body.scheduled_posts or {}, body
  end

  function c:scheduled_post(job_id)
    return (send("get", job_path(job_id)))
  end

  function c:edit_scheduled(job_id, changes)
    local path = job_path(job_id)
    if type(changes) ~= "table" or next(changes) == nil then
      invalid("edit_scheduled needs at least one change")
    end
    for k in pairs(changes) do
      if not EDIT_KEYS[k] then invalid("unknown scheduled post change " .. tostring(k)) end
    end
    return (send("patch", path, { body = changes, unknown = UNKNOWN_SCHEDULE }))
  end

  function c:cancel_scheduled(job_id)
    return (send("delete", job_path(job_id), { unknown = UNKNOWN_SCHEDULE }))
  end
end

local function add_insights(c, send)
  function c:analytics(profile, platforms, o)
    local path = "/analytics/" .. segment(profile, "profile")
    local params = pick(o or {}, { "page_id", "page_urn", "days", "location_id" })
    params.platforms = table.concat(platform_list(platforms), ",")
    return (send("get", path, { query = params }))
  end

  function c:comments(profile, platform, o)
    o = o or {}
    local params = pick(o, {
      "post_id", "post_url", "limit", "after", "comment_id", "moderation_status", "depth",
      "parent_height",
    })
    params.user = required(profile, "profile")
    params.platform = required(platform, "platform")
    if not (o.post_id or o.post_url) then
      invalid("comments needs post_id or post_url")
    end
    return (send("get", "/uploadposts/comments", { query = params }))
  end

  function c:best_times(profile, platform, o)
    local params = pick(o or {}, { "timezone", "top", "refresh", "page_urn", "facebook_page_id" })
    params.profile_username = required(profile, "profile")
    params.platform = required(platform, "platform")
    return (send("get", "/uploadposts/best-times", { query = params }))
  end

  function c:facebook_pages(profile)
    return send("get", "/uploadposts/facebook/pages", { query = { profile = profile } }).pages or {}
  end

  function c:linkedin_pages(profile)
    return send("get", "/uploadposts/linkedin/pages", { query = { profile = profile } }).pages or {}
  end

  function c:pinterest_boards(profile)
    local body = send("get", "/uploadposts/pinterest/boards", { query = { user = profile } })
    return body.boards or {}, body
  end
end

function M.client(opts)
  opts = opts or {}
  local key = opts.api_key or env.get("UPLOAD_POST_API_KEY")
  if not key or trim(key) == "" then
    invalid("api_key required (opts.api_key or UPLOAD_POST_API_KEY)")
  end
  local base_url = checked_base(opts.base_url or "https://api.upload-post.com/api")
  local send = transport(trim(key), base_url)
  local c = {}
  add_account(c, send)
  add_publishing(c, send)
  add_status(c, send)
  add_schedule(c, send)
  add_insights(c, send)
  return c
end

return M

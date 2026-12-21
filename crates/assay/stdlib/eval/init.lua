--- @module assay.eval
--- @description LLM agent evaluations — YAML task sets, HTTP/A2A/custom target adapters, checks built on the check builtin, an LLM judge, tracing, stats, and JSON/Markdown/JUnit/Datadog reporters.
--- @category devtools
--- @keywords eval, evaluation, benchmark, agent, llm, judge, grader, test, suite, benchmark, a2a, traceparent, junit, report
--- @quickref M.load(source) -> set | Load and validate a YAML eval set from a path or YAML string
--- @quickref M.validate(set) -> set | Validate a set table, normalising task turns
--- @quickref M.run(set, adapter, opts?) -> results | Run a set against an adapter
--- @quickref M.http_adapter(opts) -> adapter | Plain HTTP JSON target adapter (assay- or OpenAI-shaped replies)
--- @quickref M.a2a_adapter(opts) -> adapter | A2A message/send target adapter
--- @quickref M.report_json(results) -> string | JSON report
--- @quickref M.report_markdown(results) -> string | Markdown report
--- @quickref M.report_junit(results) -> string | JUnit XML report for CI
--- @quickref M.report(results, format) -> string | Report by format name: json, markdown, junit
--- @quickref M.report_datadog(results, client, opts) -> experiment | Push results to a Datadog experiment
--- @quickref M.compare(baseline, candidate) -> diff | Per-task baseline vs candidate comparison

local M = {}

local function fail(msg)
  error("eval: " .. msg)
end

local function is_array(t)
  return type(t) == "table" and (rawget(t, 1) ~= nil or next(t) == nil)
end

local function is_string_array(t)
  if not is_array(t) then return false end
  for _, v in ipairs(t) do
    if type(v) ~= "string" then return false end
  end
  return true
end

-- Results must stay JSON-encodable: keep scalars and plain tables, drop
-- functions and userdata a custom adapter may have stashed in meta.
local function sanitize(value)
  local kind = type(value)
  if kind == "table" then
    local out = {}
    for k, v in pairs(value) do
      local clean = sanitize(v)
      if clean ~= nil then out[k] = clean end
    end
    return out
  end
  if kind == "string" or kind == "number" or kind == "boolean" then
    return value
  end
  return nil
end

local function normalize_turns(task)
  if is_array(task.turns) and #task.turns > 0 then
    local turns = {}
    for _, turn in ipairs(task.turns) do
      turns[#turns + 1] = { role = turn.role, content = turn.content or turn.text }
    end
    return turns
  end
  if type(task.input) == "string" then
    return { { role = "user", content = task.input } }
  end
  if is_array(task.input) then
    local turns = {}
    for _, turn in ipairs(task.input) do
      turns[#turns + 1] = { role = turn.role, content = turn.content or turn.text }
    end
    return turns
  end
  return nil
end

local function turns_text(turns)
  local lines = {}
  for _, turn in ipairs(turns or {}) do
    lines[#lines + 1] = tostring(turn.role) .. ": " .. tostring(turn.content or turn.text or "")
  end
  return table.concat(lines, "\n")
end

local TASK_FIELDS = {
  id = true, input = true, turns = true, tags = true,
  skip = true, xfail = true, expect = true,
}
local EXPECT_FIELDS = {
  tools = true, tool_equivalents = true, facts = true, judge = true, code = true,
}
local FACT_FIELDS = {
  kind = true, text = true, pattern = true, value = true, tolerance = true,
}
local TOOL_FIELDS = { name = true, any_of = true, args_subset = true }

local function check_unknown(table_value, allowed, where)
  for key in pairs(table_value) do
    if not allowed[key] then
      fail(where .. ": unknown field " .. tostring(key))
    end
  end
end

local function validate_reason(value, where, field)
  if value == nil or value == false then return end
  if value ~= true and type(value) ~= "string" then
    fail(where .. ": " .. field .. " must be a reason string or true")
  end
end

local function validate_tool(tool, where)
  if type(tool) ~= "table" then fail(where .. ": each tool must be a table") end
  check_unknown(tool, TOOL_FIELDS, where)
  local has_name = tool.name ~= nil
  local has_any = tool.any_of ~= nil
  if has_name == has_any then
    fail(where .. ": set exactly one of name or any_of")
  end
  if has_name and type(tool.name) ~= "string" then fail(where .. ": name must be a string") end
  if has_any and not is_string_array(tool.any_of) then
    fail(where .. ": any_of must be an array of tool names")
  end
  if tool.args_subset ~= nil and type(tool.args_subset) ~= "table" then
    fail(where .. ": args_subset must be a table")
  end
end

local function validate_fact(fact, where)
  if type(fact) ~= "table" then fail(where .. ": each fact must be a table") end
  check_unknown(fact, FACT_FIELDS, where)
  if fact.kind == "contains" then
    if type(fact.text) ~= "string" then fail(where .. ": contains fact needs text") end
  elseif fact.kind == "regex" then
    if type(fact.pattern) ~= "string" then fail(where .. ": regex fact needs pattern") end
    local ok, err = pcall(regex.match, "", fact.pattern)
    if not ok then fail(where .. ": invalid regex pattern: " .. tostring(err)) end
  elseif fact.kind == "numeric" then
    if type(fact.value) ~= "number" then fail(where .. ": numeric fact needs a numeric value") end
    if fact.tolerance ~= nil and (type(fact.tolerance) ~= "number" or fact.tolerance < 0) then
      fail(where .. ": numeric tolerance must be a number >= 0")
    end
  else
    fail(where .. ": fact kind must be contains, regex, or numeric")
  end
end

local function validate_expect(expect, where)
  if expect == nil then return end
  if type(expect) ~= "table" then fail(where .. ": expect must be a table") end
  check_unknown(expect, EXPECT_FIELDS, where)
  if expect.tools ~= nil then
    if not is_array(expect.tools) then fail(where .. ": expect.tools must be an array") end
    for _, tool in ipairs(expect.tools) do validate_tool(tool, where .. " tool") end
  end
  if expect.tool_equivalents ~= nil then
    if type(expect.tool_equivalents) ~= "table" then
      fail(where .. ": expect.tool_equivalents must be a table")
    end
    for name, aliases in pairs(expect.tool_equivalents) do
      if type(name) ~= "string" or not is_string_array(aliases) then
        fail(where .. ": tool_equivalents must map names to arrays of names")
      end
    end
  end
  if expect.facts ~= nil then
    if not is_array(expect.facts) then fail(where .. ": expect.facts must be an array") end
    for _, fact in ipairs(expect.facts) do validate_fact(fact, where .. " fact") end
  end
  if expect.judge ~= nil and expect.judge ~= true and expect.judge ~= false then
    if type(expect.judge) ~= "table" then fail(where .. ": expect.judge must be true or a table") end
    check_unknown(expect.judge, { prompt = true }, where .. " judge")
    if expect.judge.prompt ~= nil and type(expect.judge.prompt) ~= "string" then
      fail(where .. ": expect.judge.prompt must be a string")
    end
  end
  if expect.code ~= nil and type(expect.code) ~= "function" then
    fail(where .. ": expect.code must be a function (Lua sets only)")
  end
end

local function validate_task(task, index, seen_ids)
  local where = "task #" .. index
  if type(task) ~= "table" then fail(where .. " must be a table") end
  if type(task.id) == "string" and task.id ~= "" then where = "task " .. task.id end
  check_unknown(task, TASK_FIELDS, where)
  if type(task.id) ~= "string" or task.id == "" then
    fail(where .. ": id must be a non-empty string")
  end
  if seen_ids[task.id] then fail(where .. ": duplicate task id " .. task.id) end
  seen_ids[task.id] = true
  if task.input ~= nil and task.turns ~= nil then
    fail(where .. ": set either input or turns, not both")
  end
  local turns = normalize_turns(task)
  if not turns or #turns == 0 then
    fail(where .. ": needs input (a prompt string or turns) or turns")
  end
  for turn_index, turn in ipairs(turns) do
    if type(turn.role) ~= "string" or turn.role == "" then
      fail(where .. ": turn " .. turn_index .. " needs a role")
    end
    if type(turn.content) ~= "string" then
      fail(where .. ": turn " .. turn_index .. " needs content text")
    end
  end
  task.turns = turns
  task.input = nil
  if task.tags ~= nil and not is_string_array(task.tags) then
    fail(where .. ": tags must be an array of strings")
  end
  validate_reason(task.skip, where, "skip")
  validate_reason(task.xfail, where, "xfail")
  if task.skip and task.xfail then fail(where .. ": set skip or xfail, not both") end
  validate_expect(task.expect, where)
end

--- Validate a set table in place and return it. Task input is replaced by
--- normalised turns, so validating or running the same set twice is safe.
function M.validate(set)
  if type(set) ~= "table" then
    fail("set must be a table, or a YAML path/string passed to eval.load")
  end
  if set.name ~= nil and type(set.name) ~= "string" then fail("set.name must be a string") end
  if type(set.tasks) ~= "table" or #set.tasks == 0 then
    fail("set.tasks must be a non-empty array of tasks")
  end
  local seen_ids = {}
  for index, task in ipairs(set.tasks) do
    validate_task(task, index, seen_ids)
  end
  return set
end

--- Load a YAML eval set from a file path, or parse a YAML string.
function M.load(source)
  if type(source) ~= "string" then fail("load needs a path or YAML string") end
  local text = source
  if fs.exists(source) then text = fs.read(source) end
  local ok, parsed = pcall(yaml.parse, text)
  if not ok then fail("could not parse YAML set: " .. tostring(parsed)) end
  return M.validate(parsed)
end

local function normalize_tool_calls(raw_calls)
  local out = {}
  for _, tc in ipairs(raw_calls or {}) do
    if type(tc) == "string" then
      out[#out + 1] = { name = tc, args = {} }
    elseif type(tc) == "table" then
      local fn = type(tc["function"]) == "table" and tc["function"] or nil
      local name = tc.name or (fn and fn.name) or ""
      local args = tc.args or tc.arguments or (fn and fn.arguments) or {}
      if type(args) == "string" then
        local ok, parsed = pcall(json.parse, args)
        args = ok and parsed or { _raw = args }
      end
      args = sanitize(args) or {}
      out[#out + 1] = { name = name, args = args }
    end
  end
  return out
end

local function reply_text(raw)
  local text = raw.text or raw.content or raw.output
  if type(text) == "string" then return text end
  if text == nil then return "" end
  return tostring(text)
end

local function normalize_reply(raw, elapsed_s)
  if type(raw) ~= "table" then
    fail("adapter returned " .. type(raw) .. " (expected a reply table)")
  end
  local timings = raw.timings or {}
  local usage = raw.usage or {}
  return {
    text = reply_text(raw),
    tool_calls = normalize_tool_calls(raw.tool_calls),
    timings = {
      first_token_s = timings.first_token_s,
      total_s = timings.total_s or elapsed_s,
    },
    usage = {
      input_tokens = usage.input_tokens or usage.prompt_tokens or 0,
      output_tokens = usage.output_tokens or usage.completion_tokens or 0,
      cost_usd = usage.cost_usd or usage.cost or 0,
    },
    meta = sanitize(raw.meta) or {},
  }
end

local function merge_headers(base, extra)
  local headers = {}
  for k, v in pairs(base or {}) do headers[k] = v end
  for k, v in pairs(extra or {}) do headers[k] = v end
  return headers
end

local function decode_body(resp)
  if not resp.body or resp.body == "" then return nil end
  local ok, parsed = pcall(json.parse, resp.body)
  if ok then return parsed end
  return nil
end

local function task_turns(task)
  local turns = normalize_turns(task)
  if not turns then fail("task " .. tostring(task.id) .. " has no input turns") end
  return turns
end

--- A plain HTTP JSON adapter: POSTs {model, messages, ...} and accepts an
--- assay-shaped reply ({text, tool_calls, timings, usage, meta}) or an
--- OpenAI-shaped chat completion. Non-2xx raises with the HTTP status.
function M.http_adapter(adapter_opts)
  adapter_opts = adapter_opts or {}
  if not adapter_opts.url then fail("http_adapter needs a url") end
  local adapter = { kind = "http", url = adapter_opts.url, model = adapter_opts.model }

  function adapter:run(task, ctx)
    local body = { messages = task_turns(task) }
    if adapter.model then body.model = adapter.model end
    for k, v in pairs(adapter_opts.body or {}) do body[k] = v end
    if adapter_opts.request_mapper then
      body = adapter_opts.request_mapper(task, ctx, body)
    end
    local headers = merge_headers(adapter_opts.headers, {
      ["Content-Type"] = "application/json",
      ["Accept"] = "application/json",
      traceparent = ctx.traceparent,
    })
    if adapter_opts.api_key then
      headers.Authorization = "Bearer " .. adapter_opts.api_key
    end
    local call_opts = { headers = headers }
    local timeout = ctx.timeout_s or adapter_opts.timeout_s
    if timeout then call_opts.timeout = timeout end
    local resp = http.post(adapter.url, body, call_opts)
    if resp.status < 200 or resp.status >= 300 then
      error("http adapter: HTTP " .. resp.status .. ": " .. (resp.body or ""))
    end
    local decoded = decode_body(resp)
    if decoded == nil then return { text = resp.body or "" } end
    if adapter_opts.response_mapper then
      return adapter_opts.response_mapper(decoded, task, ctx)
    end
    if decoded.choices == nil and (decoded.text ~= nil or decoded.tool_calls ~= nil
      or decoded.usage ~= nil or decoded.timings ~= nil or decoded.meta ~= nil) then
      return decoded
    end
    local choice = decoded.choices and decoded.choices[1] or nil
    local message = choice and choice.message or {}
    local meta = {}
    if decoded.model ~= nil then meta.model = decoded.model end
    if decoded.id ~= nil then meta.id = decoded.id end
    return {
      text = message.content or (choice and choice.text) or "",
      tool_calls = message.tool_calls,
      usage = decoded.usage,
      meta = meta,
    }
  end

  return adapter
end

--- An A2A adapter: JSON-RPC message/send with the task turns as text parts.
function M.a2a_adapter(adapter_opts)
  adapter_opts = adapter_opts or {}
  if not adapter_opts.url then fail("a2a_adapter needs a url") end
  local adapter = { kind = "a2a", url = adapter_opts.url, model = adapter_opts.model }

  function adapter:run(task, ctx)
    local turns = task_turns(task)
    local parts = {}
    for _, turn in ipairs(turns) do
      parts[#parts + 1] = { kind = "text", text = turn.content }
    end
    local body = {
      jsonrpc = "2.0",
      id = 1,
      method = "message/send",
      params = {
        message = {
          kind = "message",
          role = turns[#turns].role,
          parts = parts,
          messageId = ctx.trace_id,
        },
        metadata = { traceparent = ctx.traceparent, task_id = task.id },
      },
    }
    local headers = merge_headers(adapter_opts.headers, {
      ["Content-Type"] = "application/json",
      Accept = "application/json",
      traceparent = ctx.traceparent,
    })
    local call_opts = { headers = headers }
    local timeout = ctx.timeout_s or adapter_opts.timeout_s
    if timeout then call_opts.timeout = timeout end
    local resp = http.post(adapter.url, body, call_opts)
    if resp.status < 200 or resp.status >= 300 then
      error("a2a adapter: HTTP " .. resp.status .. ": " .. (resp.body or ""))
    end
    local decoded = decode_body(resp)
    if decoded == nil then return { text = resp.body or "" } end
    if adapter_opts.response_mapper then
      return adapter_opts.response_mapper(decoded, task, ctx)
    end
    if decoded.error ~= nil then
      local message = type(decoded.error) == "table" and decoded.error.message or nil
      error("a2a adapter: " .. (message or "JSON-RPC error " .. json.encode(decoded.error)))
    end
    local result = decoded.result or decoded
    if result.text ~= nil or result.tool_calls ~= nil then return result end
    local result_parts = result.parts
    if result_parts == nil and result.artifacts and result.artifacts[1] then
      result_parts = result.artifacts[1].parts
    end
    local texts, tool_calls = {}, {}
    for _, part in ipairs(result_parts or {}) do
      if type(part) == "table" and part.text ~= nil then
        texts[#texts + 1] = part.text
      elseif type(part) == "table" and type(part.data) == "table"
        and (part.data.name ~= nil or part.data.tool ~= nil) then
        tool_calls[#tool_calls + 1] = {
          name = part.data.name or part.data.tool,
          args = part.data.args or part.data.arguments or part.data,
        }
      end
    end
    local meta = {}
    if result.status ~= nil then
      meta.status = type(result.status) == "table" and result.status.state or result.status
    end
    if result.taskId ~= nil then meta.task_id = result.taskId end
    if result.contextId ~= nil then meta.context_id = result.contextId end
    return { text = table.concat(texts, "\n"), tool_calls = tool_calls, meta = meta }
  end

  return adapter
end

local function judge_text(decoded, kind)
  if type(decoded) ~= "table" then return nil end
  if kind == "anthropic" then
    local block = decoded.content and decoded.content[1] or nil
    return block and block.text or nil
  end
  local choice = decoded.choices and decoded.choices[1] or nil
  local content = choice and choice.message and choice.message.content or nil
  if type(content) == "string" then return content end
  if type(content) == "table" then
    local texts = {}
    for _, part in ipairs(content) do
      if type(part) == "table" and part.text ~= nil then texts[#texts + 1] = part.text end
    end
    return table.concat(texts, "\n")
  end
  return nil
end

local function parse_verdict(content)
  if type(content) ~= "string" or content == "" then
    return false, "judge returned no verdict text"
  end
  local ok_json, decoded = pcall(json.parse, content)
  if ok_json and type(decoded) == "table" and decoded.pass ~= nil then
    return decoded.pass == true,
      decoded.reasoning or decoded.reason or decoded.explanation or tostring(content)
  end
  local upper = string.upper(content)
  local pass_at = string.find(upper, "PASS", 1, true)
  local fail_at = string.find(upper, "FAIL", 1, true)
  if pass_at and (not fail_at or pass_at < fail_at) then
    return true, string.sub(content, 1, 300)
  end
  if fail_at then return false, string.sub(content, 1, 300) end
  return false, "judge gave no PASS/FAIL verdict: " .. string.sub(content, 1, 200)
end

local function judge_endpoint(judge, kind)
  local url = judge.url:gsub("/+$", "")
  if kind == "anthropic" then
    if url:match("/v1/messages$") or url:match("/messages$") then return url end
    if url:match("/v1$") then return url .. "/messages" end
    return url .. "/v1/messages"
  end
  if url:match("/chat/completions$") then return url end
  return url .. "/chat/completions"
end

local function http_judge(judge, prompt, ctx)
  if type(judge) ~= "table" or type(judge.url) ~= "string" or judge.url == "" then
    return false, "judge needs a url"
  end
  local kind = judge.kind or "openai"
  if kind ~= "openai" and kind ~= "anthropic" then
    return false, "judge kind must be openai or anthropic"
  end
  local headers = merge_headers(judge.headers, {
    ["Content-Type"] = "application/json",
    Accept = "application/json",
  })
  local body
  if kind == "anthropic" then
    if judge.api_key then headers["x-api-key"] = judge.api_key end
    headers["anthropic-version"] = judge.anthropic_version or "2023-06-01"
    body = {
      model = judge.model,
      max_tokens = judge.max_tokens or 256,
      messages = { { role = "user", content = prompt } },
    }
  else
    if judge.api_key then headers.Authorization = "Bearer " .. judge.api_key end
    body = { model = judge.model, messages = { { role = "user", content = prompt } } }
  end
  local call_opts = { headers = headers }
  local timeout = judge.timeout_s or (ctx and ctx.timeout_s)
  if timeout then call_opts.timeout = timeout end
  local resp = http.post(judge_endpoint(judge, kind), body, call_opts)
  if resp.status < 200 or resp.status >= 300 then
    return false, "judge HTTP " .. resp.status .. ": " .. (resp.body or "")
  end
  local decoded = decode_body(resp)
  return parse_verdict(judge_text(decoded, kind))
end

local function run_judge(judge_cfg, task, reply, ctx, prompt_override)
  if type(judge_cfg) == "function" then
    local ok, verdict, reasoning = pcall(judge_cfg, task, reply)
    if not ok then return false, "judge raised: " .. tostring(verdict) end
    if type(verdict) == "table" then
      return verdict.pass == true, verdict.reasoning or verdict.reason or "judge verdict"
    end
    return verdict == true, reasoning or "judge verdict"
  end
  local instruction = prompt_override
    or (type(judge_cfg) == "table" and judge_cfg.prompt)
    or "You are grading an agent reply against a task. Reply PASS if the reply satisfies the task, otherwise FAIL."
  local prompt = instruction
    .. "\n\nTask input:\n" .. turns_text(task.turns)
    .. "\n\nAgent reply:\n" .. reply.text
    .. "\n\nAnswer PASS or FAIL followed by a one-sentence reason."
  return http_judge(judge_cfg, prompt, ctx)
end

local function subset_match(expected, actual)
  if type(expected) == "table" then
    if type(actual) ~= "table" then return false end
    for key, value in pairs(expected) do
      if not subset_match(value, actual[key]) then return false end
    end
    return true
  end
  return expected == actual
end

local function equivalent_tool_names(expect, tool)
  local names = {}
  if tool.any_of then
    for _, name in ipairs(tool.any_of) do names[#names + 1] = name end
  else
    names[#names + 1] = tool.name
    local aliases = expect.tool_equivalents and expect.tool_equivalents[tool.name] or {}
    for _, alias in ipairs(aliases) do names[#names + 1] = alias end
  end
  local set = {}
  for _, name in ipairs(names) do set[name] = true end
  return set, names
end

local function apply_checks(task, reply, c, ctx, judge_cfg)
  local collected = {}
  local function snapshot(label, fn)
    local before = #c:result().checks
    fn()
    local checks = c:result().checks
    for index = before + 1, #checks do
      checks[index].label = label
      collected[#collected + 1] = checks[index]
    end
  end

  local expect = task.expect or {}
  for _, tool in ipairs(expect.tools or {}) do
    local name_set, names = equivalent_tool_names(expect, tool)
    local found = nil
    for _, call in ipairs(reply.tool_calls) do
      if name_set[call.name] then found = call break end
    end
    snapshot("tool:" .. table.concat(names, "|"), function()
      c:eq(found ~= nil, true,
        "required tool call (" .. table.concat(names, ", ") .. ") was made")
      if found ~= nil and tool.args_subset ~= nil then
        local matched = subset_match(tool.args_subset, found.args)
        c:eq(matched, true, "tool args subset " .. json.encode(tool.args_subset)
          .. " (actual: " .. json.encode(found.args) .. ")")
      end
    end)
  end

  for _, fact in ipairs(expect.facts or {}) do
    snapshot("fact:" .. fact.kind, function()
      if fact.kind == "contains" then
        c:contains(reply.text, fact.text, "reply contains " .. json.encode(fact.text))
      elseif fact.kind == "regex" then
        local ok_match, matched = pcall(regex.match, reply.text, fact.pattern)
        c:eq(ok_match and matched == true, true, "reply matches /" .. fact.pattern .. "/")
      elseif fact.kind == "numeric" then
        local tolerance = fact.tolerance or 0
        local best, best_delta = nil, nil
        for _, text_number in ipairs(regex.find_all(reply.text, "-?\\d+\\.?\\d*") or {}) do
          local number = tonumber(text_number)
          if number ~= nil then
            local delta = math.abs(number - fact.value)
            if best_delta == nil or delta < best_delta then
              best, best_delta = number, delta
            end
          end
        end
        c:eq(best_delta ~= nil and best_delta <= tolerance, true,
          "reply has a number within " .. tostring(tolerance) .. " of "
            .. tostring(fact.value) .. " (closest: " .. tostring(best) .. ")")
      end
    end)
  end

  if expect.judge then
    local prompt_override = type(expect.judge) == "table" and expect.judge.prompt or nil
    snapshot("judge", function()
      local judged_ok, reasoning = run_judge(judge_cfg, task, reply, ctx, prompt_override)
      c:eq(judged_ok, true, reasoning)
    end)
  end

  if expect.code ~= nil then
    snapshot("code", function()
      local ok_code, result = pcall(expect.code, task, reply, c)
      if not ok_code then
        c:eq(false, true, "code check raised: " .. tostring(result))
      elseif result == false then
        c:eq(false, true, "code check returned false")
      end
    end)
  end

  return collected
end

local INFRA_PATTERNS = {
  "timeout", "timed out", "429", "rate limit", "too many requests",
  "500", "502", "503", "504", "bad gateway", "service unavailable",
  "gateway timeout", "temporarily unavailable", "connection reset",
  "connection refused", "socket",
}

local function is_infra_error(message)
  local lowered = string.lower(tostring(message))
  for _, pattern in ipairs(INFRA_PATTERNS) do
    if string.find(lowered, pattern, 1, true) then return true end
  end
  return false
end

local function call_adapter(adapter, task, ctx)
  if type(adapter) == "function" then return adapter(task, ctx) end
  if type(adapter) == "table" and type(adapter.run) == "function" then
    return adapter.run(adapter, task, ctx)
  end
  fail("adapter must be a function or a table with run(task, ctx)")
end

local function reason_text(value, fallback)
  if type(value) == "string" then return value end
  return fallback
end

local function run_task(task, adapter, opts, judge_cfg)
  local entry = {
    id = task.id,
    tags = task.tags or {},
    input = type(task.input) == "string" and task.input or task.turns,
  }
  if task.skip then
    entry.status = "skipped"
    entry.reason = reason_text(task.skip, "skipped")
    return entry
  end

  local digest = crypto.hash(crypto.random(32), "sha256")
  local trace_id = string.sub(digest, 1, 32)
  local span_id = string.sub(digest, 33, 48)
  entry.trace_id = trace_id
  entry.span_id = span_id
  entry.traceparent = "00-" .. trace_id .. "-" .. span_id .. "-01"

  local retries = opts.retries or 0
  local backoff = opts.retry_backoff_s or 0.5
  local raw, elapsed, attempts = nil, 0, 0
  while attempts <= retries do
    attempts = attempts + 1
    local ctx = {
      trace_id = trace_id,
      span_id = span_id,
      traceparent = entry.traceparent,
      task_id = task.id,
      timeout_s = opts.timeout_s,
      attempt = attempts,
    }
    local started = time()
    local ok_call, result = pcall(call_adapter, adapter, task, ctx)
    elapsed = time() - started
    if ok_call and opts.timeout_s and elapsed > opts.timeout_s then
      ok_call = false
      result = "timeout: adapter took " .. string.format("%.3f", elapsed)
        .. "s (limit " .. tostring(opts.timeout_s) .. "s)"
    end
    if ok_call then
      raw = result
      break
    end
    local infra = is_infra_error(result)
    if infra and attempts <= retries then
      local wait = backoff * (2 ^ (attempts - 1))
      if wait > 0 then sleep(wait) end
    else
      entry.status = "error"
      entry.error = tostring(result)
      entry.error_kind = infra and "infra" or "adapter"
      entry.attempts = attempts
      entry.latency_s = elapsed
      return entry
    end
  end
  entry.attempts = attempts

  local ok_norm, reply = pcall(normalize_reply, raw, elapsed)
  if not ok_norm then
    entry.status = "error"
    entry.error = tostring(reply)
    entry.error_kind = "adapter"
    entry.latency_s = elapsed
    return entry
  end
  entry.reply = reply
  entry.latency_s = reply.timings.total_s

  local checker = check.new(task.id)
  local ctx = {
    trace_id = trace_id,
    span_id = span_id,
    traceparent = entry.traceparent,
    task_id = task.id,
    timeout_s = opts.timeout_s,
  }
  entry.checks = apply_checks(task, reply, checker, ctx, judge_cfg)
  local failed = checker:result().failed
  if task.xfail then
    entry.status = failed > 0 and "xfail" or "xpass"
    entry.reason = reason_text(task.xfail, "expected failure")
  else
    entry.status = failed == 0 and "pass" or "fail"
  end
  return entry
end

local function pass_rate_of(counts)
  local denominator = counts.passed + counts.failed + counts.errored + counts.xpassed
  if denominator == 0 then return 0 end
  return counts.passed / denominator
end

local function new_counts()
  return {
    total = 0, passed = 0, failed = 0, errored = 0,
    skipped = 0, xfailed = 0, xpassed = 0,
  }
end

local function bump(counts, status)
  counts.total = counts.total + 1
  if status == "pass" then counts.passed = counts.passed + 1
  elseif status == "fail" then counts.failed = counts.failed + 1
  elseif status == "error" then counts.errored = counts.errored + 1
  elseif status == "skipped" then counts.skipped = counts.skipped + 1
  elseif status == "xfail" then counts.xfailed = counts.xfailed + 1
  elseif status == "xpass" then counts.xpassed = counts.xpassed + 1 end
end

local function summarize(set, entries)
  local counts = new_counts()
  local by_tag = {}
  local latencies = {}
  local total_cost = 0
  for _, entry in ipairs(entries) do
    bump(counts, entry.status)
    for _, tag in ipairs(entry.tags or {}) do
      if by_tag[tag] == nil then by_tag[tag] = new_counts() end
      bump(by_tag[tag], entry.status)
    end
    if entry.status ~= "skipped" and entry.latency_s ~= nil then
      latencies[#latencies + 1] = entry.latency_s
    end
    if entry.reply and entry.reply.usage then
      total_cost = total_cost + (entry.reply.usage.cost_usd or 0)
    end
  end
  for _, tag_counts in pairs(by_tag) do
    tag_counts.pass_rate = pass_rate_of(tag_counts)
  end
  table.sort(latencies)
  local median_s, p95_s = nil, nil
  if #latencies > 0 then
    local half = math.floor(#latencies / 2)
    if #latencies % 2 == 1 then
      median_s = latencies[half + 1]
    else
      median_s = (latencies[half] + latencies[half + 1]) / 2
    end
    local rank = math.ceil(0.95 * #latencies)
    p95_s = latencies[math.max(1, math.min(rank, #latencies))]
  end
  return {
    name = set.name,
    ok = counts.failed == 0 and counts.errored == 0 and counts.xpassed == 0,
    total = counts.total,
    passed = counts.passed,
    failed = counts.failed,
    errored = counts.errored,
    skipped = counts.skipped,
    xfailed = counts.xfailed,
    xpassed = counts.xpassed,
    pass_rate = pass_rate_of(counts),
    by_tag = by_tag,
    latency = { median_s = median_s, p95_s = p95_s, count = #latencies },
    total_cost_usd = total_cost,
    tasks = entries,
  }
end

--- Run a set (table, YAML path, or YAML string) against an adapter.
---
--- Options: concurrency, timeout_s, retries, retry_backoff_s, judge,
--- target_model, min_pass_rate (with min_pass_rate_behavior "error" by
--- default or "return"), on_task(entry), datadog {client, project_id,
--- dataset_id?, experiment_name?, metadata?}, report_format + report_path.
function M.run(source, adapter, opts)
  opts = opts or {}
  local set = type(source) == "string" and M.load(source) or M.validate(source)
  if adapter == nil then fail("run needs an adapter (function or table with run)") end

  local judge_cfg = opts.judge or set.judge
  local needs_judge = false
  for _, task in ipairs(set.tasks) do
    if not task.skip and task.expect and task.expect.judge then needs_judge = true end
  end
  if needs_judge and not judge_cfg then
    fail("this set needs an LLM judge but none is configured; "
      .. "pass opts.judge = { kind = \"openai\", url = ..., model = ... }")
  end
  local target_model = opts.target_model
    or (type(adapter) == "table" and adapter.model or nil)
  if type(judge_cfg) == "table" and judge_cfg.model ~= nil
    and target_model ~= nil and judge_cfg.model == target_model then
    fail("judge model '" .. tostring(judge_cfg.model)
      .. "' is the same as the target model; a judge must differ from the target")
  end

  local concurrency = opts.concurrency or 1
  if type(concurrency) ~= "number" or concurrency < 1 then
    fail("concurrency must be a number >= 1")
  end
  concurrency = math.floor(concurrency)

  local started = time()
  local entries = {}
  local use_async = concurrency > 1 and type(async) == "table"
    and type(async.spawn) == "function"
  if use_async then
    local index = 1
    while index <= #set.tasks do
      local handles = {}
      for offset = 0, concurrency - 1 do
        local task_index = index + offset
        if task_index > #set.tasks then break end
        local task = set.tasks[task_index]
        local handle = async.spawn(function()
          local ok_task, result = pcall(run_task, task, adapter, opts, judge_cfg)
          if ok_task then return result end
          return {
            id = task.id, tags = task.tags or {}, status = "error",
            error = tostring(result), error_kind = "adapter",
          }
        end)
        handles[#handles + 1] = { index = task_index, handle = handle }
      end
      for _, pending in ipairs(handles) do
        entries[pending.index] = pending.handle.await()[1]
      end
      index = index + concurrency
    end
  else
    for index, task in ipairs(set.tasks) do
      entries[index] = run_task(task, adapter, opts, judge_cfg)
    end
  end

  local results = summarize(set, entries)
  results.duration_s = time() - started

  if opts.on_task then
    for _, entry in ipairs(entries) do opts.on_task(entry) end
  end
  if opts.datadog ~= nil then
    local dd = opts.datadog
    local client = dd.client or dd
    results.datadog_experiment = M.report_datadog(results, client, dd)
  end
  if opts.report_format and opts.report_path then
    fs.write(opts.report_path, M.report(results, opts.report_format))
  end

  if opts.min_pass_rate ~= nil and results.pass_rate < opts.min_pass_rate then
    local behavior = opts.min_pass_rate_behavior or "error"
    if behavior == "error" then
      fail(string.format("pass rate %.3f below min_pass_rate %.3f (%d/%d passed)",
        results.pass_rate, opts.min_pass_rate, results.passed,
        results.passed + results.failed + results.errored + results.xpassed))
    elseif behavior ~= "return" then
      fail("min_pass_rate_behavior must be \"error\" or \"return\"")
    end
  end
  return results
end

local function fmt_value(value)
  if value == nil then return "nil" end
  if type(value) == "table" then
    local ok_encode, encoded = pcall(json.encode, value)
    return ok_encode and encoded or "?"
  end
  return tostring(value)
end

local function fmt_seconds(value)
  if value == nil then return "-" end
  return string.format("%.3f", value)
end

--- JSON report for a results table.
function M.report_json(results)
  return json.encode(results)
end

--- Markdown report: summary, per-task table, then every failure in full.
function M.report_markdown(results)
  local lines = {}
  lines[#lines + 1] = "# Eval report: " .. tostring(results.name or "unnamed")
  lines[#lines + 1] = ""
  lines[#lines + 1] = "- Pass rate: " .. string.format("%.1f%%", (results.pass_rate or 0) * 100)
    .. " (" .. tostring(results.passed) .. "/" .. tostring(results.total) .. " tasks)"
  lines[#lines + 1] = "- Passed: " .. tostring(results.passed)
    .. ", failed: " .. tostring(results.failed)
    .. ", errors: " .. tostring(results.errored)
    .. ", skipped: " .. tostring(results.skipped)
    .. ", xfail: " .. tostring(results.xfailed)
    .. ", xpass: " .. tostring(results.xpassed)
  local latency = results.latency or {}
  lines[#lines + 1] = "- Latency median: " .. fmt_seconds(latency.median_s)
    .. "s, p95: " .. fmt_seconds(latency.p95_s) .. "s"
  lines[#lines + 1] = "- Total cost (USD): " .. string.format("%.6f", results.total_cost_usd or 0)
  lines[#lines + 1] = ""
  lines[#lines + 1] = "## Tasks"
  lines[#lines + 1] = ""
  lines[#lines + 1] = "| Task | Status | Latency (s) | Checks |"
  lines[#lines + 1] = "| --- | --- | --- | --- |"
  for _, entry in ipairs(results.tasks or {}) do
    lines[#lines + 1] = "| " .. tostring(entry.id) .. " | " .. tostring(entry.status)
      .. " | " .. fmt_seconds(entry.latency_s) .. " | " .. tostring(#(entry.checks or {})) .. " |"
  end
  lines[#lines + 1] = ""
  lines[#lines + 1] = "## Failures"
  local any_failure = false
  for _, entry in ipairs(results.tasks or {}) do
    if entry.status == "fail" or entry.status == "error" or entry.status == "xpass" then
      any_failure = true
      lines[#lines + 1] = ""
      lines[#lines + 1] = "### " .. tostring(entry.id) .. " (" .. tostring(entry.status) .. ")"
      if entry.error ~= nil then
        lines[#lines + 1] = "- error: " .. tostring(entry.error)
      end
      for _, check_entry in ipairs(entry.checks or {}) do
        if not check_entry.ok then
          lines[#lines + 1] = "- " .. tostring(check_entry.label or check_entry.name)
            .. ": " .. tostring(check_entry.msg or "")
            .. " (expected " .. fmt_value(check_entry.expected)
            .. ", actual " .. fmt_value(check_entry.actual) .. ")"
        end
      end
    end
  end
  if not any_failure then
    lines[#lines + 1] = ""
    lines[#lines + 1] = "No failures."
  end
  return table.concat(lines, "\n") .. "\n"
end

local function xml_escape(value)
  return tostring(value)
    :gsub("&", "&amp;")
    :gsub("<", "&lt;")
    :gsub(">", "&gt;")
    :gsub('"', "&quot;")
    :gsub("'", "&apos;")
end

--- JUnit XML report for CI: failures, errors, and skipped/xfail tasks.
function M.report_junit(results)
  local suite_name = xml_escape(results.name or "assay.eval")
  local failures = (results.failed or 0) + (results.xpassed or 0)
  local skipped = (results.skipped or 0) + (results.xfailed or 0)
  local lines = {
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
    string.format("<testsuites><testsuite name=\"%s\" tests=\"%d\" failures=\"%d\" errors=\"%d\" skipped=\"%d\">",
      suite_name, results.total or 0, failures, results.errored or 0, skipped),
  }
  for _, entry in ipairs(results.tasks or {}) do
    local head = string.format("<testcase classname=\"%s\" name=\"%s\" time=\"%s\"",
      suite_name, xml_escape(entry.id), fmt_seconds(entry.latency_s ~= nil and entry.latency_s or 0))
    if entry.status == "pass" then
      lines[#lines + 1] = head .. "/>"
    elseif entry.status == "skipped" or entry.status == "xfail" then
      lines[#lines + 1] = head .. "><skipped message=\""
        .. xml_escape(entry.reason or entry.status) .. "\"/></testcase>"
    elseif entry.status == "error" then
      lines[#lines + 1] = head .. "><error message=\"" .. xml_escape(entry.error or "")
        .. "\">" .. xml_escape(entry.error or "") .. "</error></testcase>"
    else
      local messages, details = {}, {}
      if entry.status == "xpass" then
        messages[#messages + 1] = "unexpected pass (task is marked xfail)"
      end
      for _, check_entry in ipairs(entry.checks or {}) do
        if not check_entry.ok then
          messages[#messages + 1] = tostring(check_entry.label or check_entry.name)
            .. ": " .. tostring(check_entry.msg or "")
          details[#details + 1] = messages[#messages]
        end
      end
      if entry.error ~= nil then
        messages[#messages + 1] = tostring(entry.error)
        details[#details + 1] = tostring(entry.error)
      end
      lines[#lines + 1] = head .. "><failure message=\"" .. xml_escape(table.concat(messages, "; "))
        .. "\">" .. xml_escape(table.concat(details, "\n")) .. "</failure></testcase>"
    end
  end
  lines[#lines + 1] = "</testsuite></testsuites>"
  return table.concat(lines, "\n") .. "\n"
end

--- Render a report by format name: "json", "markdown", or "junit".
function M.report(results, format_name)
  local normalized = string.lower(tostring(format_name or ""))
  if normalized == "json" then return M.report_json(results) end
  if normalized == "markdown" then return M.report_markdown(results) end
  if normalized == "junit" then return M.report_junit(results) end
  fail("unknown report format " .. tostring(format_name) .. " (use json, markdown, or junit)")
end

--- Push results to Datadog as an experiment: one span per task plus an
--- eval_pass metric and one metric per check. Returns the experiment.
function M.report_datadog(results, client, dd_opts)
  dd_opts = dd_opts or {}
  if type(client) ~= "table" or type(client.experiments) ~= "table" then
    fail("report_datadog needs a datadog client (require(\"assay.datadog\").client(...))")
  end
  if not dd_opts.project_id then fail("report_datadog needs opts.project_id") end
  local metadata = {}
  for key, value in pairs(dd_opts.metadata or {}) do metadata[key] = value end
  metadata.pass_rate = results.pass_rate
  metadata.passed = results.passed
  metadata.total = results.total
  metadata.assay_eval = true
  local experiment = client.experiments:create({
    project_id = dd_opts.project_id,
    dataset_id = dd_opts.dataset_id,
    name = dd_opts.experiment_name
      or ((results.name or "eval") .. " " .. tostring(math.floor(time()))),
    metadata = metadata,
  })
  local records = {}
  for _, entry in ipairs(results.tasks or {}) do
    if entry.status ~= "skipped" then
      local passed = entry.status == "pass" or entry.status == "xfail"
      local reasoning = entry.error or entry.status
      for _, check_entry in ipairs(entry.checks or {}) do
        if not check_entry.ok and check_entry.msg ~= nil then
          reasoning = tostring(check_entry.msg)
          break
        end
      end
      local metrics = {
        {
          label = "eval_pass",
          assessment = passed and "pass" or "fail",
          score_value = passed and 1 or 0,
          reasoning = reasoning,
        },
      }
      for _, check_entry in ipairs(entry.checks or {}) do
        metrics[#metrics + 1] = {
          label = "check:" .. tostring(check_entry.label or check_entry.name),
          assessment = check_entry.ok and "pass" or "fail",
          score_value = check_entry.ok and 1 or 0,
          reasoning = check_entry.msg,
        }
      end
      local record = {
        span_id = entry.span_id,
        trace_id = entry.trace_id,
        name = "eval_task",
        project_id = dd_opts.project_id,
        dataset_id = dd_opts.dataset_id,
        duration_s = entry.latency_s,
        status = passed and "ok" or "error",
        input = entry.input,
        output = entry.reply and entry.reply.text or nil,
        metrics = metrics,
      }
      if entry.error ~= nil then record.error = { message = entry.error } end
      records[#records + 1] = record
    end
  end
  client.experiments:push_results(experiment.id, records)
  return experiment
end

local function task_index(results)
  local indexed = {}
  for _, entry in ipairs(results.tasks or {}) do indexed[entry.id] = entry end
  return indexed
end

local function is_ok_status(status)
  return status == "pass" or status == "xfail"
end

--- Compare a baseline results table against a candidate: per-task change
--- (regression, improvement, unchanged, added, removed) and latency deltas.
function M.compare(baseline, candidate)
  if type(baseline) ~= "table" or type(candidate) ~= "table" then
    fail("compare needs baseline and candidate results tables")
  end
  local base_by_id = task_index(baseline)
  local cand_by_id = task_index(candidate)
  local diff = {
    tasks = {},
    regressions = {},
    improvements = {},
    added = {},
    removed = {},
    baseline = { pass_rate = baseline.pass_rate, passed = baseline.passed, total = baseline.total },
    candidate = { pass_rate = candidate.pass_rate, passed = candidate.passed, total = candidate.total },
    pass_rate_delta = (candidate.pass_rate or 0) - (baseline.pass_rate or 0),
  }
  local function visit(id)
    local base = base_by_id[id]
    local cand = cand_by_id[id]
    local row = {
      baseline_status = base and base.status or nil,
      candidate_status = cand and cand.status or nil,
      baseline_latency_s = base and base.latency_s or nil,
      candidate_latency_s = cand and cand.latency_s or nil,
    }
    if base and cand and base.latency_s ~= nil and cand.latency_s ~= nil then
      row.latency_delta_s = cand.latency_s - base.latency_s
    end
    if base == nil then
      row.change = "added"
      diff.added[#diff.added + 1] = id
    elseif cand == nil then
      row.change = "removed"
      diff.removed[#diff.removed + 1] = id
    elseif is_ok_status(base.status) and not is_ok_status(cand.status) then
      row.change = "regression"
      diff.regressions[#diff.regressions + 1] = id
    elseif not is_ok_status(base.status) and is_ok_status(cand.status) then
      row.change = "improvement"
      diff.improvements[#diff.improvements + 1] = id
    else
      row.change = "unchanged"
    end
    diff.tasks[id] = row
  end
  for _, entry in ipairs(baseline.tasks or {}) do visit(entry.id) end
  for _, entry in ipairs(candidate.tasks or {}) do
    if base_by_id[entry.id] == nil then visit(entry.id) end
  end
  return diff
end

return M

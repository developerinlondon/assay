--- @module assay.datadog
--- @description Datadog LLM Observability (Agent Observability) — projects, datasets and records, experiments, and span search.
--- @category observability
--- @icon datadog
--- @keywords datadog, llm-obs, agent-observability, dataset, experiment, span, trace, project, record, evaluation, ml-app
--- @quickref c.projects:list() -> [project] | Projects in the org
--- @quickref c.projects:create(name, description?) -> project | Create a project (returns the existing one on a name conflict)
--- @quickref c.projects:find_or_create(name, description?) -> project | Existing project by name, or a new one
--- @quickref c.datasets:create(project_id, name, opts?) -> dataset | Create a dataset in a project
--- @quickref c.datasets:list(project_id) -> [dataset] | Datasets in a project
--- @quickref c.datasets:versions(project_id, dataset_id) -> [version] | Active versions of a dataset
--- @quickref c.datasets:append_records(project_id, dataset_id, records, opts?) -> [record] | Append input/expected_output/metadata records
--- @quickref c.experiments:create(spec) -> experiment | Create an experiment from project, dataset, name, metadata
--- @quickref c.experiments:list(opts?) -> [experiment] | Experiments, optionally query-filtered
--- @quickref c.experiments:push_event(experiment_id, event) -> data | Push raw spans/metrics for an experiment
--- @quickref c.experiments:push_results(experiment_id, records) -> data | Push one span plus metrics per record
--- @quickref c:search_spans(opts?) -> data | Search LLM Observability spans by filter

local url = require("assay.url")

local M = {}

local SPAN_SEARCH = "/spans/events/search"
local SPAN_FILTERS = "from to query trace_id span_id span_kind span_name ml_app tags"
local EXPERIMENT_FILTERS = "filter[project_id] filter[dataset_id] filter[id] filter[name] "
  .. "filter[experiment] filter[metadata] filter[parent_experiment_id] filter[is_deleted] "
  .. "include[user_data] include[dataset_names] page[cursor] page[limit]"

local V1 = "/api/v2/llm-obs/v1"
local MAX_WAIT_S = 30

function M.client(opts)
  opts = opts or {}
  local site = opts.site or env.get("DD_SITE") or "datadoghq.com"
  local api_key = opts.api_key or env.get("DD_API_KEY")
  local app_key = opts.app_key or env.get("DD_APP_KEY")
  if env.isolated and not api_key then
    error("datadog: a key is required: host credentials are off for this VM")
  end
  local base_url = (opts.base_url or ("https://api." .. site)):gsub("/+$", "")
  local max_retries = opts.max_retries
  if max_retries == nil then max_retries = 3 end
  local retry_delay_s = opts.retry_delay_s or 0.5
  local timeout_s = opts.timeout_s

  local function headers()
    local h = { ["Accept"] = "application/json" }
    if api_key then h["DD-API-KEY"] = api_key end
    if app_key then h["DD-APPLICATION-KEY"] = app_key end
    return h
  end

  local function build_query(params)
    if not params then return "" end
    local parts = {}
    for k, v in pairs(params) do
      if type(v) == "table" then
        parts[#parts + 1] = url.encode(k) .. "=" .. url.encode(table.concat(v, ","))
      elseif v ~= nil then
        parts[#parts + 1] = url.encode(k) .. "=" .. url.encode(v)
      end
    end
    table.sort(parts)
    return #parts > 0 and "?" .. table.concat(parts, "&") or ""
  end

  local function decode(resp)
    if resp.body and resp.body ~= "" then
      local ok, parsed = pcall(json.parse, resp.body)
      if ok then return parsed end
    end
    return nil
  end

  local function retry_after(resp)
    if type(resp.headers) ~= "table" then return nil end
    local said = tonumber(resp.headers["retry-after"] or resp.headers["Retry-After"])
    if not said or said ~= said or said < 0 then return nil end
    return math.min(said, MAX_WAIT_S)
  end

  -- A 429 was not processed. After a 5xx a write may have happened, so only a
  -- read is sent again.
  local function retryable(status, read)
    return status == 429 or (read and status >= 500 and status <= 599)
  end

  -- One request with retries on 429/5xx. Retry-After beats the exponential
  -- guess; both are capped. Exhaustion and other statuses raise with the
  -- status and body, per the module contract.
  local function request(verb, path_str, body, query_params)
    local address = base_url .. V1 .. path_str .. build_query(query_params)
    local send = verb == "GET" and http.get or http.post
    local attempt = 0
    while true do
      attempt = attempt + 1
      local call_opts = { headers = headers() }
      if timeout_s then call_opts.timeout = timeout_s end
      if body ~= nil then call_opts.headers["Content-Type"] = "application/json" end
      local resp
      if body ~= nil then
        resp = send(address, body, call_opts)
      else
        resp = send(address, call_opts)
      end
      if resp.status >= 200 and resp.status < 300 then
        local parsed = decode(resp)
        if type(parsed) == "table" and parsed.data ~= nil then return parsed.data end
        return parsed
      end
      local read = verb == "GET" or path_str == SPAN_SEARCH
      if retryable(resp.status, read) and attempt <= max_retries then
        local wait = retry_after(resp)
          or math.min(retry_delay_s * (2 ^ (attempt - 1)), MAX_WAIT_S)
        if wait > 0 then sleep(wait) end
      else
        error("datadog: " .. verb .. " " .. path_str .. " HTTP " .. resp.status
          .. ": " .. (resp.body or ""))
      end
    end
  end

  local function get(path_str, query_params)
    return request("GET", path_str, nil, query_params)
  end

  local function post(path_str, body)
    return request("POST", path_str, body)
  end

  local function project_path(project_id, suffix)
    return "/" .. url.segment(project_id) .. suffix
  end

  local c = {}

  c.projects = {}

  function c.projects:list()
    local data = get("/projects")
    return data or {}
  end

  function c.projects:create(name, description)
    local attributes = { name = name }
    if description ~= nil then attributes.description = description end
    return post("/projects", { data = { type = "projects", attributes = attributes } })
  end

  function c.projects:find_or_create(name, description)
    for _, project in ipairs(c.projects:list()) do
      if project.attributes and project.attributes.name == name then
        return project
      end
    end
    return c.projects:create(name, description)
  end

  c.datasets = {}

  function c.datasets:create(project_id, name, dataset_opts)
    dataset_opts = dataset_opts or {}
    local attributes = { name = name }
    if dataset_opts.description ~= nil then attributes.description = dataset_opts.description end
    if dataset_opts.metadata ~= nil then attributes.metadata = dataset_opts.metadata end
    return post(project_path(project_id, "/datasets"),
      { data = { type = "datasets", attributes = attributes } })
  end

  function c.datasets:list(project_id)
    local data = get(project_path(project_id, "/datasets"))
    return data or {}
  end

  function c.datasets:versions(project_id, dataset_id)
    local data = get(project_path(project_id,
      "/datasets/" .. url.segment(dataset_id) .. "/versions"))
    return data or {}
  end

  function c.datasets:append_records(project_id, dataset_id, records, append_opts)
    append_opts = append_opts or {}
    local wire_records = {}
    for _, record in ipairs(records) do
      if type(record) == "string" then
        wire_records[#wire_records + 1] = { input = record }
      else
        local wire = {}
        if record.input ~= nil then wire.input = record.input end
        if record.expected_output ~= nil then wire.expected_output = record.expected_output end
        if record.metadata ~= nil then wire.metadata = record.metadata end
        wire_records[#wire_records + 1] = wire
      end
    end
    local attributes = { records = wire_records }
    if append_opts.deduplicate ~= nil then attributes.deduplicate = append_opts.deduplicate end
    return post(project_path(project_id,
        "/datasets/" .. url.segment(dataset_id) .. "/records"),
      { data = { type = "datasets", attributes = attributes } })
  end

  c.experiments = {}

  function c.experiments:create(spec)
    if type(spec) ~= "table" or not spec.project_id then
      error("datadog: experiments:create needs spec.project_id")
    end
    if not spec.name then error("datadog: experiments:create needs spec.name") end
    local attributes = { project_id = spec.project_id, name = spec.name }
    if spec.dataset_id ~= nil then attributes.dataset_id = spec.dataset_id end
    if spec.dataset_version ~= nil then attributes.dataset_version = spec.dataset_version end
    if spec.description ~= nil then attributes.description = spec.description end
    if spec.metadata ~= nil then attributes.metadata = spec.metadata end
    if spec.config ~= nil then attributes.config = spec.config end
    if spec.parent_experiment_id ~= nil then
      attributes.parent_experiment_id = spec.parent_experiment_id
    end
    if spec.ensure_unique ~= nil then attributes.ensure_unique = spec.ensure_unique end
    if spec.run_count ~= nil then attributes.run_count = spec.run_count end
    return post("/experiments", { data = { type = "experiments", attributes = attributes } })
  end

  function c.experiments:list(list_opts)
    local query_params = url.only_keys(list_opts and list_opts.query, EXPERIMENT_FILTERS,
      "datadog: experiments:list")
    local data = get("/experiments", query_params)
    return data or {}
  end

  local function events_body(spans, metrics)
    local attributes = {}
    if spans ~= nil then attributes.spans = spans end
    if metrics ~= nil then attributes.metrics = metrics end
    return { data = { type = "experiments", attributes = attributes } }
  end

  function c.experiments:push_event(experiment_id, event)
    return post("/experiments/" .. url.segment(experiment_id) .. "/events",
      events_body(event.spans, event.metrics))
  end

  local function record_span(record)
    local span = {}
    span.span_id = record.span_id or crypto.random(8)
    span.trace_id = record.trace_id or crypto.random(16)
    span.name = record.name or "assay.eval"
    if record.project_id ~= nil then span.project_id = record.project_id end
    if record.dataset_id ~= nil then span.dataset_id = record.dataset_id end
    if record.status ~= nil then span.status = record.status end
    if record.duration_ns ~= nil then
      span.duration = record.duration_ns
    elseif record.duration_s ~= nil then
      span.duration = math.floor(record.duration_s * 1e9)
    end
    if record.start_ns ~= nil then span.start_ns = record.start_ns end
    if record.tags ~= nil then span.tags = record.tags end
    local meta = {}
    if record.input ~= nil then meta.input = record.input end
    if record.output ~= nil then meta.output = record.output end
    if record.expected_output ~= nil then meta.expected_output = record.expected_output end
    if record.error ~= nil then meta.error = record.error end
    if next(meta) ~= nil then span.meta = meta end
    return span
  end

  local function record_metric(metric, span_id)
    local wire = { span_id = span_id }
    for _, field in ipairs({
      "label", "metric_type", "assessment", "score_value", "boolean_value",
      "categorical_value", "json_value", "reasoning", "metadata", "tags", "error",
    }) do
      if metric[field] ~= nil then wire[field] = metric[field] end
    end
    wire.timestamp_ms = metric.timestamp_ms or math.floor(time() * 1000)
    return wire
  end

  -- Records are per-task results: one span each, plus every metric the
  -- record carries (label, pass/fail assessment, score, reasoning).
  function c.experiments:push_results(experiment_id, records)
    local spans, metrics = {}, {}
    for _, record in ipairs(records) do
      local span = record_span(record)
      spans[#spans + 1] = span
      for _, metric in ipairs(record.metrics or {}) do
        metrics[#metrics + 1] = record_metric(metric, span.span_id)
      end
    end
    return post("/experiments/" .. url.segment(experiment_id) .. "/events",
      events_body(spans, metrics))
  end

  function c:search_spans(search_opts)
    search_opts = search_opts or {}
    local filter = {}
    local given = url.only_keys(search_opts.filter, SPAN_FILTERS, "datadog: search_spans")
    for k, v in pairs(given or {}) do filter[k] = v end
    for _, field in ipairs({
      "from", "to", "query", "trace_id", "span_id", "span_kind", "span_name", "ml_app", "tags",
    }) do
      if search_opts[field] ~= nil and filter[field] == nil then
        filter[field] = search_opts[field]
      end
    end
    local attributes = { filter = filter, sort = search_opts.sort or "-start_ns" }
    if search_opts.limit ~= nil or search_opts.cursor ~= nil then
      attributes.page = { limit = search_opts.limit, cursor = search_opts.cursor }
    end
    if search_opts.include_attachments ~= nil or search_opts.time_offset ~= nil then
      attributes.options = {
        include_attachments = search_opts.include_attachments,
        time_offset = search_opts.time_offset,
      }
    end
    return post(SPAN_SEARCH, { data = { type = "spans", attributes = attributes } })
  end

  c.search = c.search_spans

  c.site = site
  c.base_url = base_url
  c.authenticated = api_key ~= nil and api_key ~= ""

  return c
end

return M

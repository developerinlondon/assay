--- @module assay.gitlab
--- @description GitLab REST API v4 — projects, repositories, commits, merge requests, pipelines, issues, releases, container registry.
--- @category devtools
--- @icon gitlab
--- @keywords gitlab, git, ci, cd, merge-request, pipeline, repository, commit, registry, release
--- @quickref c.projects:get(id) -> table|nil | Get project details
--- @quickref c.files:raw(project, path, opts?) -> string|nil | Read raw file content
--- @quickref c.commits:create(project, opts) -> table | Atomic multi-file commit
--- @quickref c.merge_requests:list(project, opts?) -> [table] | List merge requests
--- @quickref c.merge_requests:create(project, opts) -> table | Create merge request
--- @quickref c.merge_requests:merge(project, iid, opts?) -> table | Accept a merge request
--- @quickref c.pipelines:list(project, opts?) -> [table] | List CI/CD pipelines
--- @quickref c.pipelines:create(project, opts) -> table | Trigger a new pipeline
--- @quickref c.branches:list(project, opts?) -> [table] | List branches
--- @quickref c.tags:list(project, opts?) -> [table] | List tags
--- @quickref c.releases:list(project, opts?) -> [table] | List releases
--- @quickref c.issues:list(project, opts?) -> [table] | List issues

local urls = require("assay.url")

local M = {}

-- The option keys each call accepts. GitLab also reads credentials and `sudo`
-- from parameters, so nothing outside these lists is sent.
local OPTIONS = {
  ["projects:list"] =
    "page per_page pagination page_token cursor order_by sort active archived id_after "
    .. "id_before imported include_hidden include_pending_delete last_activity_after "
    .. "last_activity_before marked_for_deletion_on membership min_access_level owned "
    .. "repository_checksum_failed repository_storage search search_namespaces simple starred "
    .. "statistics topic topic_id updated_after updated_before visibility wiki_checksum_failed "
    .. "with_custom_attributes with_issues_enabled with_merge_requests_enabled "
    .. "with_programming_language custom_attributes",
  ["files:read"] = "ref",
  ["files:write"] =
    "branch commit_message author_email author_name start_branch last_commit_id content "
    .. "encoding execute_filemode",
  ["files:delete"] = "branch commit_message author_email author_name start_branch last_commit_id",
  ["repository:tree"] =
    "page per_page pagination page_token cursor order_by sort path recursive ref "
    .. "with_last_commit",
  ["commits:list"] =
    "page per_page pagination page_token cursor order_by sort all author first_parent follow "
    .. "order path ref_name since trailers until with_stats",
  ["commits:create"] =
    "branch commit_message actions allow_empty author_email author_name force start_branch "
    .. "start_project start_sha stats",
  ["commits:cherry_pick"] = "branch dry_run message",
  ["branches:list"] = "page per_page pagination page_token cursor order_by sort regex search",
  ["branches:create"] = "branch ref skip_ci",
  ["tags:list"] = "page per_page pagination page_token cursor order_by sort search",
  ["tags:create"] = "tag_name ref message",
  ["merge_requests:list"] =
    "page per_page pagination page_token cursor order_by sort approved_by_ids "
    .. "approved_by_usernames approver_ids assignee_id assignee_username author_id author_username "
    .. "created_after created_before deployed_after deployed_before draft environment iids in "
    .. "labels merge_user_id merge_user_username merged_after merged_before milestone "
    .. "my_reaction_emoji non_archived not reviewer_id reviewer_username scope search "
    .. "source_branch state target_branch updated_after updated_before view wip "
    .. "with_labels_details with_merge_status_recheck",
  ["merge_requests:create"] =
    "allow_collaboration allow_maintainer_to_push assignee_id assignee_ids description labels "
    .. "merge_after milestone_id milestone remove_source_branch reviewer_ids squash target_branch "
    .. "title source_branch approvals_before_merge target_project_id",
  ["merge_requests:update"] =
    "allow_collaboration allow_maintainer_to_push assignee_id assignee_ids description labels "
    .. "merge_after milestone_id milestone remove_source_branch reviewer_ids squash target_branch "
    .. "title add_labels remove_labels discussion_locked lock_version state_event",
  ["merge_requests:merge"] =
    "auto_merge merge_commit_message merge_when_pipeline_succeeds sha "
    .. "should_remove_source_branch squash_commit_message squash",
  ["notes:list"] = "page per_page pagination page_token cursor order_by sort activity_filter",
  ["pipelines:list"] =
    "page per_page pagination page_token cursor order_by sort created_after created_before ids "
    .. "iids name ref scope sha source status updated_after updated_before username yaml_errors",
  ["pipelines:create"] = "ref variables inputs",
  ["jobs:list"] = "page per_page pagination page_token cursor order_by sort scope include_retried",
  ["releases:list"] =
    "page per_page pagination page_token cursor order_by sort include_html_description "
    .. "updated_after updated_before",
  ["releases:create"] = "name tag_name tag_message description ref milestones milestone_ids assets released_at",
  ["releases:update"] = "name description milestones milestone_ids released_at",
  ["issues:list"] =
    "page per_page pagination page_token cursor order_by sort assignee_id assignee_username "
    .. "author_id author_username closed_by_id confidential created_after created_before due_date "
    .. "epic_id health_status iids in issue_type iteration_id iteration_title labels milestone "
    .. "milestone_id my_reaction_emoji non_archived not scope search state updated_after "
    .. "updated_before weight with_labels_details",
  ["issues:create"] =
    "assignee_id assignee_ids confidential description due_date epic_id epic_iid issue_type "
    .. "labels milestone_id milestone severity start_date title weight created_at "
    .. "discussion_to_resolve iid merge_request_to_resolve_discussions_of",
  ["issues:update"] =
    "assignee_id assignee_ids confidential description due_date epic_id epic_iid issue_type "
    .. "labels milestone_id milestone severity start_date title weight add_labels remove_labels "
    .. "discussion_locked lock_version state_event updated_at",
  ["groups:list"] =
    "page per_page pagination page_token cursor order_by sort active all_available archived "
    .. "marked_for_deletion_on min_access_level owned repository_storage search skip_groups "
    .. "statistics top_level_only visibility with_custom_attributes",
  ["groups:projects"] =
    "page per_page pagination page_token cursor order_by sort active archived id_after "
    .. "id_before include_ancestor_groups include_subgroups min_access_level owned search simple "
    .. "starred topic visibility with_custom_attributes with_issues_enabled "
    .. "with_merge_requests_enabled with_security_reports with_shared",
  ["hooks:write"] =
    "url name description token signing_token branch_filter_strategy custom_headers "
    .. "custom_webhook_template url_variables enable_ssl_verification log_failed_deliveries "
    .. "log_successful_deliveries duo_flow_callback_enabled push_events push_events_branch_filter "
    .. "tag_push_events issues_events confidential_issues_events merge_requests_events note_events "
    .. "confidential_note_events job_events pipeline_events wiki_page_events deployment_events "
    .. "releases_events milestone_events feature_flag_events resource_access_token_events "
    .. "resource_deploy_token_events emoji_events vulnerability_events",
  ["users:list"] =
    "page per_page pagination page_token cursor order_by sort active admins blocked "
    .. "created_after created_before exclude_active exclude_external exclude_humans "
    .. "exclude_internal extern_uid external humans provider public_email search two_factor "
    .. "username without_project_bots without_projects",
  ["environments:list"] = "page per_page pagination page_token cursor order_by sort name search states",
  ["deploy_tokens:create"] = "name scopes expires_at username",
}

for call, words in pairs(OPTIONS) do
  local keys = {}
  for word in words:gmatch("%S+") do keys[word] = true end
  OPTIONS[call] = keys
end

-- Array and negated filters are spelled `key[]` and `not[key]`.
local function option_name(key)
  if type(key) ~= "string" then return nil end
  local name = key:gsub("%[%]$", "")
  return name:match("^not%[([%w_]+)%]$") or name
end

local function checked(call, given)
  if given == nil then return nil end
  if type(given) ~= "table" then
    error("gitlab: " .. call .. " options must be a table")
  end
  for key in pairs(given) do
    if not OPTIONS[call][option_name(key)] then
      error("gitlab: unknown option '" .. tostring(key) .. "' for " .. call)
    end
  end
  return given
end

local function scrub(value)
  if type(value) ~= "table" then return value end
  value.runners_token = nil
  for _, child in pairs(value) do scrub(child) end
  return value
end

local function parse_reply(body)
  return scrub(json.parse(body))
end

local function namespace_id(v)
  if type(v) == "number" then return urls.id(v) end
  return urls.segment(v)
end

function M.client(url, opts)
  opts = opts or {}
  local base_url = url:gsub("/+$", "")
  local token = opts.token
  local oauth_token = opts.oauth_token

  -- Shared HTTP helpers (captured by all sub-object methods as upvalues)

  local function headers()
    local h = { ["Content-Type"] = "application/json" }
    if token then
      h["PRIVATE-TOKEN"] = token
    elseif oauth_token then
      h["Authorization"] = "Bearer " .. oauth_token
    end
    return h
  end

  local function build_query(params)
    if not params then return "" end
    local parts = {}
    for k, v in pairs(params) do
      if v ~= nil then
        parts[#parts + 1] = urls.encode(k) .. "=" .. urls.encode(v)
      end
    end
    table.sort(parts)
    return #parts > 0 and "?" .. table.concat(parts, "&") or ""
  end

  local function api_get(path_str, query_params)
    local resp = http.get(base_url .. "/api/v4" .. path_str .. build_query(query_params),
      { headers = headers() })
    if resp.status == 404 then return nil end
    if resp.status ~= 200 then
      error("gitlab: GET " .. path_str .. " HTTP " .. resp.status .. ": " .. (resp.body or ""))
    end
    return parse_reply(resp.body)
  end

  local function api_get_raw(path_str, query_params)
    local h = headers()
    h["Content-Type"] = nil
    local resp = http.get(base_url .. "/api/v4" .. path_str .. build_query(query_params),
      { headers = h })
    if resp.status == 404 then return nil end
    if resp.status ~= 200 then
      error("gitlab: GET " .. path_str .. " HTTP " .. resp.status .. ": " .. (resp.body or ""))
    end
    return resp.body
  end

  local function api_post(path_str, payload)
    local resp = http.post(base_url .. "/api/v4" .. path_str, payload or {}, { headers = headers() })
    if resp.status ~= 200 and resp.status ~= 201 then
      error("gitlab: POST " .. path_str .. " HTTP " .. resp.status .. ": " .. (resp.body or ""))
    end
    return parse_reply(resp.body)
  end

  local function api_put(path_str, payload)
    local resp = http.put(base_url .. "/api/v4" .. path_str, payload or {}, { headers = headers() })
    if resp.status ~= 200 then
      error("gitlab: PUT " .. path_str .. " HTTP " .. resp.status .. ": " .. (resp.body or ""))
    end
    return parse_reply(resp.body)
  end

  local function api_delete(path_str)
    local resp = http.delete(base_url .. "/api/v4" .. path_str, { headers = headers() })
    if resp.status ~= 200 and resp.status ~= 204 then
      error("gitlab: DELETE " .. path_str .. " HTTP " .. resp.status .. ": " .. (resp.body or ""))
    end
    if resp.body and resp.body ~= "" then
      local ok, parsed = pcall(parse_reply, resp.body)
      if ok then return parsed end
    end
    return nil
  end

  local function proj(id) return "/projects/" .. namespace_id(id) end

  -- ===== Client =====

  local c = {}

  -- ===== Projects =====

  c.projects = {}

  function c.projects:list(query_opts)
    return api_get("/projects", checked("projects:list", query_opts))
  end

  function c.projects:get(id)
    return api_get(proj(id))
  end

  -- ===== Repository Files =====

  c.files = {}

  function c.files:get(project, file_path, file_opts)
    file_opts = checked("files:read", file_opts) or {}
    return api_get(proj(project) .. "/repository/files/" .. urls.segment(file_path),
      { ref = file_opts.ref or "main" })
  end

  function c.files:raw(project, file_path, file_opts)
    file_opts = checked("files:read", file_opts) or {}
    return api_get_raw(proj(project) .. "/repository/files/" .. urls.segment(file_path) .. "/raw",
      { ref = file_opts.ref or "main" })
  end

  function c.files:create(project, file_path, file_opts)
    return api_post(proj(project) .. "/repository/files/" .. urls.segment(file_path),
      checked("files:write", file_opts))
  end

  function c.files:update(project, file_path, file_opts)
    return api_put(proj(project) .. "/repository/files/" .. urls.segment(file_path),
      checked("files:write", file_opts))
  end

  function c.files:delete(project, file_path, file_opts)
    file_opts = checked("files:delete", file_opts) or {}
    local h = headers()
    local resp = http.delete(base_url .. "/api/v4" .. proj(project)
      .. "/repository/files/" .. urls.segment(file_path), {
      headers = h,
      body = json.encode(file_opts),
    })
    if resp.status ~= 204 then
      error("gitlab: DELETE file " .. file_path .. " HTTP " .. resp.status .. ": " .. (resp.body or ""))
    end
    return nil
  end

  -- ===== Repository =====

  c.repository = {}

  function c.repository:tree(project, tree_opts)
    return api_get(proj(project) .. "/repository/tree", checked("repository:tree", tree_opts))
  end

  function c.repository:compare(project, from, to)
    return api_get(proj(project) .. "/repository/compare", { from = from, to = to })
  end

  -- ===== Commits =====

  c.commits = {}

  function c.commits:list(project, commit_opts)
    return api_get(proj(project) .. "/repository/commits", checked("commits:list", commit_opts))
  end

  function c.commits:get(project, sha)
    return api_get(proj(project) .. "/repository/commits/" .. urls.segment(sha))
  end

  function c.commits:create(project, commit_opts)
    return api_post(proj(project) .. "/repository/commits", checked("commits:create", commit_opts))
  end

  function c.commits:cherry_pick(project, sha, cherry_opts)
    return api_post(proj(project) .. "/repository/commits/" .. urls.segment(sha) .. "/cherry_pick",
      checked("commits:cherry_pick", cherry_opts))
  end

  -- ===== Branches =====

  c.branches = {}

  function c.branches:list(project, branch_opts)
    return api_get(proj(project) .. "/repository/branches", checked("branches:list", branch_opts))
  end

  function c.branches:get(project, name)
    return api_get(proj(project) .. "/repository/branches/" .. urls.segment(name))
  end

  function c.branches:create(project, branch_opts)
    return api_post(proj(project) .. "/repository/branches",
      checked("branches:create", branch_opts))
  end

  function c.branches:delete(project, name)
    return api_delete(proj(project) .. "/repository/branches/" .. urls.segment(name))
  end

  -- ===== Tags =====

  c.tags = {}

  function c.tags:list(project, tag_opts)
    return api_get(proj(project) .. "/repository/tags", checked("tags:list", tag_opts))
  end

  function c.tags:get(project, name)
    return api_get(proj(project) .. "/repository/tags/" .. urls.segment(name))
  end

  function c.tags:create(project, tag_opts)
    return api_post(proj(project) .. "/repository/tags", checked("tags:create", tag_opts))
  end

  function c.tags:delete(project, name)
    return api_delete(proj(project) .. "/repository/tags/" .. urls.segment(name))
  end

  -- ===== Merge Requests =====

  c.merge_requests = {}

  function c.merge_requests:list(project, mr_opts)
    return api_get(proj(project) .. "/merge_requests", checked("merge_requests:list", mr_opts))
  end

  function c.merge_requests:get(project, iid)
    return api_get(proj(project) .. "/merge_requests/" .. urls.id(iid))
  end

  function c.merge_requests:create(project, mr_opts)
    return api_post(proj(project) .. "/merge_requests", checked("merge_requests:create", mr_opts))
  end

  function c.merge_requests:update(project, iid, mr_opts)
    return api_put(proj(project) .. "/merge_requests/" .. urls.id(iid),
      checked("merge_requests:update", mr_opts))
  end

  function c.merge_requests:merge(project, iid, merge_opts)
    return api_put(proj(project) .. "/merge_requests/" .. urls.id(iid) .. "/merge",
      checked("merge_requests:merge", merge_opts))
  end

  function c.merge_requests:approve(project, iid)
    return api_post(proj(project) .. "/merge_requests/" .. urls.id(iid) .. "/approve")
  end

  function c.merge_requests:changes(project, iid)
    return api_get(proj(project) .. "/merge_requests/" .. urls.id(iid) .. "/changes")
  end

  function c.merge_requests:notes(project, iid, note_opts)
    return api_get(proj(project) .. "/merge_requests/" .. urls.id(iid) .. "/notes",
      checked("notes:list", note_opts))
  end

  function c.merge_requests:create_note(project, iid, body)
    return api_post(proj(project) .. "/merge_requests/" .. urls.id(iid) .. "/notes", { body = body })
  end

  -- ===== Pipelines =====

  c.pipelines = {}

  function c.pipelines:list(project, pipe_opts)
    return api_get(proj(project) .. "/pipelines", checked("pipelines:list", pipe_opts))
  end

  function c.pipelines:get(project, id)
    return api_get(proj(project) .. "/pipelines/" .. urls.id(id))
  end

  function c.pipelines:create(project, pipe_opts)
    return api_post(proj(project) .. "/pipeline", checked("pipelines:create", pipe_opts))
  end

  function c.pipelines:cancel(project, id)
    return api_post(proj(project) .. "/pipelines/" .. urls.id(id) .. "/cancel")
  end

  function c.pipelines:retry(project, id)
    return api_post(proj(project) .. "/pipelines/" .. urls.id(id) .. "/retry")
  end

  function c.pipelines:delete(project, id)
    return api_delete(proj(project) .. "/pipelines/" .. urls.id(id))
  end

  function c.pipelines:jobs(project, pipeline_id, job_opts)
    return api_get(proj(project) .. "/pipelines/" .. urls.id(pipeline_id) .. "/jobs",
      checked("jobs:list", job_opts))
  end

  -- ===== Jobs =====

  c.jobs = {}

  function c.jobs:list(project, job_opts)
    return api_get(proj(project) .. "/jobs", checked("jobs:list", job_opts))
  end

  function c.jobs:get(project, id)
    return api_get(proj(project) .. "/jobs/" .. urls.id(id))
  end

  function c.jobs:retry(project, id)
    return api_post(proj(project) .. "/jobs/" .. urls.id(id) .. "/retry")
  end

  function c.jobs:cancel(project, id)
    return api_post(proj(project) .. "/jobs/" .. urls.id(id) .. "/cancel")
  end

  function c.jobs:log(project, id)
    return api_get_raw(proj(project) .. "/jobs/" .. urls.id(id) .. "/trace")
  end

  -- ===== Releases =====

  c.releases = {}

  function c.releases:list(project, release_opts)
    return api_get(proj(project) .. "/releases", checked("releases:list", release_opts))
  end

  function c.releases:get(project, tag_name)
    return api_get(proj(project) .. "/releases/" .. urls.segment(tag_name))
  end

  function c.releases:create(project, release_opts)
    return api_post(proj(project) .. "/releases", checked("releases:create", release_opts))
  end

  function c.releases:update(project, tag_name, release_opts)
    return api_put(proj(project) .. "/releases/" .. urls.segment(tag_name),
      checked("releases:update", release_opts))
  end

  function c.releases:delete(project, tag_name)
    return api_delete(proj(project) .. "/releases/" .. urls.segment(tag_name))
  end

  -- ===== Issues =====

  c.issues = {}

  function c.issues:list(project, issue_opts)
    issue_opts = checked("issues:list", issue_opts)
    if project then
      return api_get(proj(project) .. "/issues", issue_opts)
    end
    return api_get("/issues", issue_opts)
  end

  function c.issues:get(project, iid)
    return api_get(proj(project) .. "/issues/" .. urls.id(iid))
  end

  function c.issues:create(project, issue_opts)
    return api_post(proj(project) .. "/issues", checked("issues:create", issue_opts))
  end

  function c.issues:update(project, iid, issue_opts)
    return api_put(proj(project) .. "/issues/" .. urls.id(iid),
      checked("issues:update", issue_opts))
  end

  function c.issues:notes(project, iid, note_opts)
    return api_get(proj(project) .. "/issues/" .. urls.id(iid) .. "/notes",
      checked("notes:list", note_opts))
  end

  function c.issues:create_note(project, iid, body)
    return api_post(proj(project) .. "/issues/" .. urls.id(iid) .. "/notes", { body = body })
  end

  -- ===== Groups =====

  c.groups = {}

  function c.groups:list(group_opts)
    return api_get("/groups", checked("groups:list", group_opts))
  end

  function c.groups:get(id)
    return api_get("/groups/" .. namespace_id(id))
  end

  function c.groups:projects(id, group_opts)
    return api_get("/groups/" .. namespace_id(id) .. "/projects",
      checked("groups:projects", group_opts))
  end

  -- ===== Container Registry =====

  c.registry = {}

  function c.registry:repositories(project)
    return api_get(proj(project) .. "/registry/repositories")
  end

  function c.registry:tags(project, repo_id)
    return api_get(proj(project) .. "/registry/repositories/" .. urls.id(repo_id) .. "/tags")
  end

  function c.registry:tag(project, repo_id, tag_name)
    return api_get(proj(project) .. "/registry/repositories/" .. urls.id(repo_id)
      .. "/tags/" .. urls.segment(tag_name))
  end

  function c.registry:delete_tag(project, repo_id, tag_name)
    return api_delete(proj(project) .. "/registry/repositories/" .. urls.id(repo_id)
      .. "/tags/" .. urls.segment(tag_name))
  end

  -- ===== Webhooks =====

  c.hooks = {}

  function c.hooks:list(project)
    return api_get(proj(project) .. "/hooks")
  end

  function c.hooks:get(project, id)
    return api_get(proj(project) .. "/hooks/" .. urls.id(id))
  end

  function c.hooks:create(project, hook_opts)
    return api_post(proj(project) .. "/hooks", checked("hooks:write", hook_opts))
  end

  function c.hooks:update(project, id, hook_opts)
    return api_put(proj(project) .. "/hooks/" .. urls.id(id), checked("hooks:write", hook_opts))
  end

  function c.hooks:delete(project, id)
    return api_delete(proj(project) .. "/hooks/" .. urls.id(id))
  end

  -- ===== Users =====

  c.users = {}

  function c.users:current()
    return api_get("/user")
  end

  function c.users:list(user_opts)
    return api_get("/users", checked("users:list", user_opts))
  end

  -- ===== Environments =====

  c.environments = {}

  function c.environments:list(project, env_opts)
    return api_get(proj(project) .. "/environments", checked("environments:list", env_opts))
  end

  function c.environments:get(project, id)
    return api_get(proj(project) .. "/environments/" .. urls.id(id))
  end

  -- ===== Deploy Tokens =====

  c.deploy_tokens = {}

  function c.deploy_tokens:list(project)
    return api_get(proj(project) .. "/deploy_tokens")
  end

  function c.deploy_tokens:create(project, dt_opts)
    return api_post(proj(project) .. "/deploy_tokens", checked("deploy_tokens:create", dt_opts))
  end

  function c.deploy_tokens:delete(project, id)
    return api_delete(proj(project) .. "/deploy_tokens/" .. urls.id(id))
  end

  return c
end

return M

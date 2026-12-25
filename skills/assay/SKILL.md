---
name: assay
description: Infrastructure scripting runtime — 51 modules for Kubernetes, ArgoCD, Vault, Prometheus, HTTP servers, AI agents, databases. Replaces kubectl, Python, Node.js, curl, jq in one 9 MB binary.
metadata:
  author: developerinlondon
  version: "0.6.1"
---

# Assay Skill — LLM Agent Guide

Assay is a single ~9 MB static binary that runs Lua scripts in Kubernetes. It replaces 50-250 MB
Python/Node/kubectl containers in K8s Jobs. One binary, two modes: run a `.lua` script directly, or
run a `.yaml` check config with retry/backoff/structured output.

The image is `ghcr.io/developerinlondon/assay:latest` (~9 MB compressed). Install locally with
`cargo install assay-lua` or download from GitHub Releases.

## Quick Start

```bash
# Run a Lua script
assay script.lua

# Run YAML check orchestration
assay checks.yaml

# Test Lua inline (great for quick experiments)
assay exec -e 'log.info("hello from assay")'

# Discover modules by keyword
assay context "vault"

# List all available modules
assay modules
```

## CLI Commands

| Command                     | What it does                                    |
| --------------------------- | ----------------------------------------------- |
| `assay script.lua`          | Auto-detect and run Lua script                  |
| `assay checks.yaml`         | Auto-detect and run YAML check config           |
| `assay run script.lua`      | Explicit run (same as auto-detect)              |
| `assay exec -e 'lua code'`  | Evaluate Lua inline                             |
| `assay exec script.lua`     | Run Lua file via exec subcommand                |
| `assay context "<keyword>"` | Find modules matching keyword, shows quickref   |
| `assay modules`             | List every module: embedded stdlib and builtins |

## Discovering Modules

When you need to interact with a service, use `assay context` to find the right module:

```
1. Run: assay context "<what you need>"
2. Read the output — it shows matching modules and their methods
3. Use require("assay.<module>") in your script
4. Call client methods shown in the quickref
```

Example:

```bash
$ assay context "grafana"
# Assay Module Context

## Matching Modules

### assay.grafana
Grafana monitoring and dashboards. Health, datasources, annotations, alerts, folders.
Methods:
  c:health() -> {database, version, commit} | Check Grafana health
  c:datasources() -> [{id, name, type, url}] | List all datasources
  ...
```

The output is prompt-ready Markdown. Paste it into your context or read it to know exactly which
methods exist and what they return.

## Writing Lua Scripts

All stdlib modules follow the same three-step pattern:

```lua
-- 1. Require the module
local grafana = require("assay.grafana")

-- 2. Create a client
local c = grafana.client("http://grafana:3000", { api_key = "glsa_..." })

-- 3. Call methods
local h = c:health()
assert.eq(h.database, "ok", "Grafana database unhealthy")
log.info("Grafana version: " .. h.version)
```

Auth options vary by service:

```lua
-- Token auth
local c = vault.client(url, { token = "hvs...." })

-- API key auth
local c = grafana.client(url, { api_key = "glsa_..." })

-- Username/password
local c = grafana.client(url, { username = "admin", password = "secret" })
```

## Builtins (no require needed)

These are always available in every `.lua` script.

### HTTP

| Function                          | Description                                    |
| --------------------------------- | ---------------------------------------------- |
| `http.get(url, opts?)`            | GET request, returns `{status, body, headers}` |
| `http.post(url, body, opts?)`     | POST request (auto-JSON if body is table)      |
| `http.put(url, body, opts?)`      | PUT request                                    |
| `http.patch(url, body, opts?)`    | PATCH request                                  |
| `http.delete(url, opts?)`         | DELETE request                                 |
| `http.serve(port, routes, opts?)` | Start HTTP server (async handlers)             |

Options: `{ headers = { ["X-Key"] = "value" } }`

`http.serve` response handlers accept array values for headers to emit the same header name multiple
times — required for `Set-Cookie` with multiple cookies, and useful for `Link`, `Vary`,
`Cache-Control`, etc.:

```lua
return {
  status = 200,
  headers = {
    ["Set-Cookie"] = {
      "session=abc; Path=/; HttpOnly",
      "csrf=xyz; Path=/",
    },
  },
  body = "ok",
}
```

String header values still work as before.

### Serialization

| Function                  | Description                                                                                                |
| ------------------------- | ---------------------------------------------------------------------------------------------------------- |
| `json.parse(str)`         | Parse JSON string to Lua table                                                                             |
| `json.encode(tbl)`        | Encode Lua table to JSON string                                                                            |
| `yaml.parse(str, opts?)`  | Parse YAML string to Lua table; a local tag wraps as `{ ["!tag"] = payload }` unless `opts.tags = "strip"` |
| `yaml.encode(tbl, opts?)` | Encode Lua table to YAML string; `opts.tags = "wrap"` turns a wrapped tag back into a tagged node          |
| `toml.parse(str)`         | Parse TOML string to Lua table                                                                             |
| `toml.encode(tbl)`        | Encode Lua table to TOML string                                                                            |
| `base64.encode(str)`      | Base64 encode                                                                                              |
| `base64.decode(str)`      | Base64 decode                                                                                              |

### Filesystem

| Function            | Description          |
| ------------------- | -------------------- |
| `fs.read(path)`     | Read file to string  |
| `fs.write(path, s)` | Write string to file |

### Cryptography

| Function                             | Description                                                   |
| ------------------------------------ | ------------------------------------------------------------- |
| `crypto.jwt_sign(claims, key, alg)`  | Sign JWT — alg: HS256, RS256/384/512, ES256/384               |
| `crypto.jwt_decode(token)`           | Decode `{header, claims}` WITHOUT verifying — trusted channel |
| `crypto.hash(str, alg)`              | Hash string (sha256, sha384, sha512, md5)                     |
| `crypto.hmac(key, data, alg?, raw?)` | HMAC (sha256 default, raw=true for binary)                    |
| `crypto.random(len)`                 | Secure random hex string of length `len`                      |

### Regex

| Function                         | Description              |
| -------------------------------- | ------------------------ |
| `regex.match(pattern, str)`      | Test if pattern matches  |
| `regex.find(pattern, str)`       | Find first match         |
| `regex.find_all(pattern, str)`   | Find all matches (array) |
| `regex.replace(pattern, str, r)` | Replace matches          |

### Database

| Function                         | Description                                   |
| -------------------------------- | --------------------------------------------- |
| `db.connect(url)`                | Connect (Postgres, MySQL, SQLite)             |
| `db.query(conn, sql, params?)`   | Execute query, return rows as array of tables |
| `db.execute(conn, sql, params?)` | Execute statement, return affected row count  |
| `db.close(conn)`                 | Close connection                              |

URLs: `postgres://user:pass@host:5432/db`, `mysql://...`, `sqlite:///path/to/file.db`

### DNS

| Function                         | Description                                               |
| -------------------------------- | --------------------------------------------------------- |
| `dns.lookup(name, type, opts?)`  | Look up `A`, `AAAA`, `CNAME`, `MX`, `NS` or `TXT` records |
| `dns.dnsbl(domain, list, opts?)` | Ask a DNS blacklist about a domain → `{listed, codes}`    |

Options: `{ server = "1.1.1.1", timeout_ms = 5000, tries = 2 }` — the system resolver by default,
and `server` is refused while a policy is installed.

`MX` answers are `{preference, exchange}` tables sorted lowest-first; every other type is an array
of strings, with a `TXT` record's 255-byte chunks rejoined into one. A name that does not exist is
an empty array, while a timeout or `SERVFAIL` raises — "nothing lists this domain" and "nobody
answered" mean opposite things and must not look alike.

`dns.dnsbl` reads the `127.0.0.0/8` reply a list answers with, except the whole of
`127.255.255.0/24`, which the big lists return to public resolvers to mean "you may not ask". That
one is reported in `codes` but is not a listing.

### WebSocket and Templates

| Function                          | Description                                                               |
| --------------------------------- | ------------------------------------------------------------------------- |
| `ws.connect(url, opts?)`          | Connect to WebSocket server; `opts` = `{subprotocols, headers, insecure}` |
| `ws.send(conn, msg)`              | Send text message                                                         |
| `ws.send_binary(conn, bytes)`     | Send binary frame (raw bytes)                                             |
| `ws.recv(conn)`                   | Receive message (blocking; raw bytes for binary frames)                   |
| `ws.protocol(conn)`               | Negotiated subprotocol or nil                                             |
| `ws.close(conn)`                  | Close connection                                                          |
| `template.render(path, vars)`     | Render Jinja2 template file                                               |
| `template.render_string(tmpl, v)` | Render Jinja2 template string                                             |

### Async

| Function                       | Description                        |
| ------------------------------ | ---------------------------------- |
| `async.spawn(fn)`              | Spawn async task, returns handle   |
| `async.spawn_interval(fn, ms)` | Spawn recurring task every `ms` ms |
| `handle:await()`               | Wait for task completion           |
| `handle:cancel()`              | Cancel recurring task              |

### Assertions

| Function                                      | Description                                             |
| --------------------------------------------- | ------------------------------------------------------- |
| `assert.eq(a, b, msg?)`                       | Assert equal                                            |
| `assert.ne(a, b, msg?)`                       | Assert not equal                                        |
| `assert.gt(a, b, msg?)`                       | Assert greater than                                     |
| `assert.lt(a, b, msg?)`                       | Assert less than                                        |
| `assert.contains(str, sub, msg?)`             | Assert substring present                                |
| `assert.not_nil(val, msg?)`                   | Assert not nil                                          |
| `assert.matches(str, pat, msg?)`              | Assert regex match                                      |
| `check.new(name?)`                            | Checker that records instead of raising                 |
| `c:eq/ne/gt/lt/contains/not_nil/matches(...)` | Record one check (same argument order as `assert.*`)    |
| `c:result()` / `c:ok()` / `c:raise()`         | Summary table / boolean / raise once with every failure |

Use these builtins in Assay Lua tests as well. Do not create local `assert_eq`, `assert_truthy`,
`fail`, or generic `check` wrappers in `*.test.lua` scripts; use `assert.*` directly. Small
progress-print helpers such as `ok(label)` are fine.

Run Lua suites through moon/mise tasks. For assay-engine client smoke tests use
`mise run engine-lua` or `moon run engine-lua:test`; the lifecycle runner is
`crates/assay-engine/tests-lua/run.lua` and should stay in Assay Lua instead of bash.

### Engine authentication

Use `assay.engine.auth` for sign-in, sessions and Zanzibar checks. With `assay-engine 0.11`,
applications define their own roles, memberships and approval flows. Check
[auth schema compatibility](https://assay.rs/auth-overview.html) before upgrading an existing store.

### Logging and Utilities

| Function         | Description              |
| ---------------- | ------------------------ |
| `log.debug(msg)` | Debug log                |
| `log.info(msg)`  | Info log                 |
| `log.warn(msg)`  | Warning log              |
| `log.error(msg)` | Error log                |
| `env.get(key)`   | Get environment variable |
| `sleep(secs)`    | Sleep for N seconds      |
| `time()`         | Unix timestamp (integer) |

### Temporal gRPC (optional feature)

Available when built with `--features temporal`. Native gRPC client for Temporal workflow engine.

| Function                                                                    | Description                                 |
| --------------------------------------------------------------------------- | ------------------------------------------- |
| `temporal.connect({ url, namespace? })`                                     | Connect to Temporal server, returns client  |
| `temporal.start({ url, namespace?, ... })`                                  | One-shot: connect + start workflow          |
| `client:start_workflow({ task_queue, workflow_type, workflow_id, input? })` | Start a workflow execution                  |
| `client:signal_workflow({ workflow_id, signal_name, input? })`              | Signal a running workflow                   |
| `client:query_workflow({ workflow_id, query_type, input? })`                | Query workflow state                        |
| `client:describe_workflow(workflow_id)`                                     | Get workflow status and metadata            |
| `client:get_result({ workflow_id })`                                        | Wait for workflow completion and get result |
| `client:cancel_workflow(workflow_id)`                                       | Request workflow cancellation               |
| `client:terminate_workflow(workflow_id)`                                    | Forcefully terminate a workflow             |

## Stdlib Modules Quick Reference

Client modules follow `require("assay.<name>")` then `M.client(url, opts)`.

| Module               | Description                                                                                             |
| -------------------- | ------------------------------------------------------------------------------------------------------- |
| `assay.prometheus`   | PromQL queries, alerts, targets, rules, label values, series                                            |
| `assay.alertmanager` | Manage alerts, silences, receivers, config                                                              |
| `assay.loki`         | Push logs, query with LogQL, labels, series, tail                                                       |
| `assay.grafana`      | Health, dashboards, datasources, annotations, alert rules, folders                                      |
| `assay.k8s`          | 30+ resource types, CRDs, readiness checks, pod logs, rollouts                                          |
| `assay.argocd`       | Apps, sync, health, projects, repositories, clusters                                                    |
| `assay.kargo`        | Stages, freight, promotions, warehouses, pipeline status                                                |
| `assay.flux`         | GitRepositories, Kustomizations, HelmReleases, notifications                                            |
| `assay.traefik`      | Routers, services, middlewares, entrypoints, TLS status                                                 |
| `assay.vault`        | KV secrets, policies, auth, transit, PKI, token management                                              |
| `assay.openbao`      | Alias for vault (OpenBao API-compatible)                                                                |
| `assay.certmanager`  | Certificates, issuers, ACME orders and challenges                                                       |
| `assay.eso`          | ExternalSecrets, SecretStores, ClusterSecretStores sync status                                          |
| `assay.dex`          | OIDC discovery, JWKS, health, configuration validation                                                  |
| `assay.rauthy`       | Rauthy IdP — OAuth2 client reconcile, secret rotation, presets                                          |
| `assay.zitadel`      | OIDC identity management with JWT machine auth                                                          |
| `assay.ory.kratos`   | Ory Kratos — login/registration/recovery/settings flows, identities, sessions                           |
| `assay.ory.hydra`    | Ory Hydra OAuth2/OIDC — clients, authorize URLs, tokens, login/consent, JWKs                            |
| `assay.ory.keto`     | Ory Keto ReBAC — relation tuples, permission checks, expand                                             |
| `assay.ory.rbac`     | Capability-based RBAC engine over Keto — roles + capabilities, separation of duties                     |
| `assay.ory`          | Convenience wrapper — `ory.connect()` builds kratos/hydra/keto clients together; also re-exports `rbac` |
| `assay.crossplane`   | Providers, XRDs, compositions, managed resources                                                        |
| `assay.velero`       | Backups, restores, schedules, storage locations                                                         |
| `assay.temporal`     | Workflows, task queues, schedules, signals + native gRPC (temporal feature)                             |
| `assay.harbor`       | Projects, repositories, artifacts, vulnerability scanning                                               |
| `assay.openstack`    | Keystone-authenticated OpenStack identity, compute, image, network, and quota inventory                 |
| `assay.healthcheck`  | HTTP checks, JSON path, body matching, latency, multi-check                                             |
| `assay.s3`           | S3-compatible storage (AWS, R2, MinIO) with Sig V4 auth                                                 |
| `assay.postgres`     | Postgres helpers: users, databases, grants, Vault integration                                           |
| `assay.unleash`      | Feature flags: projects, environments, features, strategies, tokens                                     |
| `assay.openclaw`     | OpenClaw AI agent — invoke tools, state, diff, approve, LLM tasks                                       |
| `assay.agents`       | Agent catalog + dispatch — ask catalog agents by secret reference, secret-free listings, coded errors   |
| `assay.gitlab`       | GitLab REST API v4 — projects, repos, commits, MRs, pipelines, registry                                 |
| `assay.github`       | GitHub REST API — PRs, issues, actions, repos, GraphQL                                                  |
| `assay.n8n`          | n8n public REST API — workflows, executions, credentials, idempotent reconcilers                        |
| `assay.clickup`      | ClickUp REST API — tasks, sprint Lists, goals, custom fields, time tracking, Docs                       |
| `assay.gmail`        | Gmail REST API with OAuth2 — search, read, reply, send, labels                                          |
| `assay.gcal`         | Google Calendar REST API with OAuth2 — events CRUD, calendar list                                       |
| `assay.oauth2`       | Google OAuth2 token management — credentials, auto-refresh, persistence                                 |
| `assay.email_triage` | Email classification — deterministic rules + LLM-assisted triage                                        |

## Common Patterns

### HTTP Health Check

```lua
#!/usr/bin/assay
local resp = http.get("http://grafana.monitoring:80/api/health")
assert.eq(resp.status, 200, "Grafana not responding")

local data = json.parse(resp.body)
assert.eq(data.database, "ok", "Grafana database unhealthy")
log.info("Grafana healthy: version=" .. data.version)
```

### JWT Auth and API Call

```lua
#!/usr/bin/assay
-- Read RSA private key from mounted secret
local key = fs.read("/secrets/jwt-key.pem")

local token = crypto.jwt_sign({
  iss = "assay-client",
  sub = "admin@example.com",
  exp = time() + 3600
}, key, "RS256")

local resp = http.get("https://api.example.com/users", {
  headers = { Authorization = "Bearer " .. token }
})

assert.eq(resp.status, 200, "API call failed")
local users = json.parse(resp.body)
log.info("Found " .. #users .. " users")
```

### Vault Secret Retrieval

```lua
#!/usr/bin/assay
local vault = require("assay.vault")

local token = env.get("VAULT_TOKEN")
local c = vault.client("http://vault:8200", { token = token })

-- Read KV v2 secret
local secret = c.kv:get("secret", "myapp/config")
assert.not_nil(secret, "Secret not found")

log.info("db_password: " .. secret.data.db_password)
```

### Kubernetes Pod Readiness Check

```lua
#!/usr/bin/assay
local k8s = require("assay.k8s")

local c = k8s.client("https://kubernetes.default.svc", {
  token = fs.read("/var/run/secrets/kubernetes.io/serviceaccount/token"),
  ca_cert = fs.read("/var/run/secrets/kubernetes.io/serviceaccount/ca.crt"),
})

-- Wait for deployment to be ready
local deploy = c:deployment("my-namespace", "my-app")
assert.not_nil(deploy, "Deployment not found")
assert.eq(deploy.status.readyReplicas, deploy.spec.replicas, "Not all replicas ready")
log.info("Deployment ready: " .. deploy.metadata.name)
```

### Prometheus Metric Query

```lua
#!/usr/bin/assay
local prom = require("assay.prometheus")

local c = prom.client("http://prometheus.monitoring:9090")

-- Check targets are up
local targets = c.targets:list()
local up_count = 0
for _, t in ipairs(targets.activeTargets) do
  if t.health == "up" then up_count = up_count + 1 end
end
assert.gt(up_count, 0, "No Prometheus targets are up")

-- Query a metric
log.info("Active targets: " .. up_count .. ", up query: " .. tostring(c.queries:instant("up")))
```

### Temporal Workflow (gRPC)

```lua
#!/usr/bin/assay
-- Native gRPC client (requires --features temporal)
local client = temporal.connect({
  url = "temporal-frontend.infra:7233",
  namespace = "my-namespace",
})

-- Start a workflow
local handle = client:start_workflow({
  task_queue = "my-queue",
  workflow_type = "ProcessOrder",
  workflow_id = "order-12345",
  input = { item = "widget", quantity = 3 },
})
log.info("Started workflow: " .. handle.run_id)

-- Check status
local info = client:describe_workflow("order-12345")
log.info("Status: " .. info.status)

-- Signal a running workflow
client:signal_workflow({
  workflow_id = "order-12345",
  signal_name = "approve",
  input = { approved_by = "admin" },
})
```

## Error Handling

Errors from stdlib methods follow the format: `"<module>: <METHOD> <path> HTTP <status>: <body>"`

Use `pcall` to catch errors without crashing the script:

```lua
local vault = require("assay.vault")

local ok, err = pcall(function()
  local c = vault.client("http://vault:8200", { token = env.get("VAULT_TOKEN") })
  return c.kv:get("secret", "myapp/config")
end)

if not ok then
  log.error("Vault read failed: " .. tostring(err))
  -- handle gracefully or re-raise
  error(err)
end
```

For 404 responses, stdlib modules return `nil` rather than raising an error:

```lua
local secret = c.kv:get("secret", "maybe/exists")
if secret == nil then
  log.warn("Secret not found, using defaults")
else
  log.info("Secret found")
end
```

## YAML Check Mode

For structured orchestration with retry, backoff, and JSON output:

```yaml
timeout: 120s
retries: 3
backoff: 5s
parallel: false

checks:
  - name: grafana-healthy
    type: http
    url: http://grafana.monitoring:80/api/health
    expect:
      status: 200
      json: ".database == \"ok\""

  - name: prometheus-targets
    type: prometheus
    url: http://prometheus.monitoring:9090
    query: "count(up)"
    expect:
      min: 1

  - name: custom-check
    type: script
    file: verify.lua
```

Check types: `http`, `prometheus`, `script`. Exit code 0 = all pass, 1 = any fail.

## Tips for LLM Agents

**Finding the right module**: Run `assay context "<service name>"` before writing any script. The
output shows exact method signatures and return types. Don't guess.

**Testing snippets**: Use `assay exec -e 'log.info(json.encode({a=1}))'` to test individual
expressions before putting them in a full script.

**In-cluster auth**: K8s service account tokens are at
`/var/run/secrets/kubernetes.io/serviceaccount/token`. Read them with `fs.read()`.

**Environment variables**: Pass secrets via env vars, read with `env.get("MY_SECRET")`. Never
hardcode credentials in scripts.

**Shebang scripts**: Add `#!/usr/bin/assay` as the first line and `chmod +x script.lua` to run
scripts directly without the `assay` prefix.

**Module not found**: every stdlib module is embedded in the binary. If `require("assay.foo")`
fails, run `assay modules` to see the exact module names.

**Lua 5.5 specifics**: Assay uses Lua 5.5 (not LuaJIT). Integer division is `//`, bitwise ops use
`&`, `|`, `~`, `<<`, `>>`. The `#` operator on tables counts only the sequence part.

**Debugging**: Add `log.info(json.encode(some_table))` to inspect table contents. The `json.encode`
builtin handles nested tables.

**Temporal gRPC vs HTTP**: The `temporal` builtin (gRPC) and `assay.temporal` stdlib (HTTP) are
complementary. Use `temporal.connect()` for starting/signaling workflows (gRPC, more reliable). Use
`require("assay.temporal").client()` for querying the Temporal Web UI (HTTP REST API).

## MCP Replacement

Assay replaces MCP (Model Context Protocol) servers with embedded Lua modules. Instead of running
separate Docker containers for each MCP server, you write one Lua script with
`require("assay.<module>")`.

| MCP Server                                | Stars | Assay Module                     | Coverage |
| ----------------------------------------- | ----- | -------------------------------- | -------- |
| modelcontextprotocol/servers (filesystem) | 79K   | `fs.read/write` builtin          | ✅ Full  |
| modelcontextprotocol/servers (fetch)      | 79K   | `http.*` builtins                | ✅ Full  |
| punkpeye/mcp-postgres                     | 3K+   | `assay.postgres`                 | ✅ Full  |
| wong2/mcp-grafana                         | 2K+   | `assay.grafana`                  | ✅ Full  |
| prometheus-community/mcp-prometheus       | 500+  | `assay.prometheus`               | ✅ Full  |
| [42 MCP servers total]                    | —     | See assay.rs/mcp-comparison.html | —        |

Key insight: MCP servers require persistent processes, auth config, and container overhead. Assay
modules are embedded Lua — zero process overhead, same binary, same auth pattern.

Run `assay context "grafana"` to get prompt-ready method signatures for any module.

## AI Agent Integration

Assay integrates with all major AI coding agents via `assay context <query>` (today) or
`assay mcp-serve` (v0.6.0).

### Claude Code

Add to `.mcp.json`:

```json
{
  "mcpServers": {
    "assay": {
      "command": "assay",
      "args": ["mcp-serve"]
    }
  }
}
```

Today — add to your AGENTS.md or .cursorrules:

```
Run `assay context <query>` to get accurate Lua method signatures before writing assay scripts.
Example: `assay context "grafana"` returns all grafana client methods with types.
```

### Cursor

Add to `.cursor/mcp.json`:

```json
{
  "mcpServers": {
    "assay": { "command": "assay", "args": ["mcp-serve"] }
  }
}
```

### Windsurf

Add to `~/.codeium/windsurf/mcp_config.json`:

```json
{
  "mcpServers": {
    "assay": { "command": "assay", "args": ["mcp-serve"] }
  }
}
```

### Cline / OpenCode

Same pattern: register `assay mcp-serve` as a stdio MCP server.

## What `assay mcp-serve` exposes

`assay mcp-serve` speaks JSON-RPC 2.0 over stdio and exposes three tools, not one per module:

| Tool            | What it does                                                                         |
| --------------- | ------------------------------------------------------------------------------------ |
| `assay_context` | Search the embedded module docs and return prompt-ready Markdown                     |
| `assay_run`     | Run a Lua `script` in a `mode`; answers `ok`, `needs_approval` or `error`            |
| `assay_resume`  | Resume a run stopped at an approval gate, with its `token` and an explicit `approve` |

An agent reads a module with `assay_context`, then writes Lua against it and runs it with
`assay_run`. Modes `readonly` and `approval` are always offered; `unrestricted` is advertised only
when the server runs with `ASSAY_MCP_UNRESTRICTED=1`, for deployments that gate access themselves.
Omitting `approve` on `assay_resume` is an error, never an approval.

See https://assay.rs/agent-guides.html for complete integration examples.

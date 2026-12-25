---
category: Monitoring & Observability
tagline: Datadog LLM Observability (Agent Observability): projects, datasets, records, experiments, and span search
---

## assay.datadog

Client for Datadog's LLM Observability APIs (`/api/v2/llm-obs/v1/...`, listed by Datadog under Agent
Observability). It covers projects, datasets with records and versions, experiments with pushed
per-record results, and span search. One use is sending `assay.eval` results to Datadog next to the
traces of the agent under test (see [eval](eval.md)).

```lua
local datadog = require("assay.datadog")
local c = datadog.client({ site = "us3.datadoghq.com" })  -- keys from DD_API_KEY / DD_APP_KEY
local project = c.projects:find_or_create("nightly-evals")
```

### Client

`datadog.client(opts)` accepts:

- `site`: Datadog site, e.g. `datadoghq.com` (default), `us3.datadoghq.com`, `datadoghq.eu`. Falls
  back to `DD_SITE`, then `datadoghq.com`. The API base is `https://api.<site>`.
- `api_key`: falls back to `DD_API_KEY`. Sent as `DD-API-KEY`.
- `app_key`: falls back to `DD_APP_KEY`. Sent as `DD-APPLICATION-KEY` when set.
- `base_url`: full API base override (proxies, tests); replaces the `https://api.<site>` base.
- `max_retries`: retries after the first attempt on 429/5xx (default 3).
- `retry_delay_s`: backoff base in seconds (default 0.5), doubling per attempt.
- `timeout_s`: per-request HTTP timeout.

`c.site`, `c.base_url`, and `c.authenticated` (an API key is set) are exposed on the client.

Responses are unwrapped. Methods return the response `data` field (an array for lists, an object for
single resources), or the whole decoded body when there is no `data` field. Failures raise `error()`
with the method, path, HTTP status, and body. 429 and 5xx responses are retried with exponential
backoff, honouring `Retry-After` (capped at 30s). Other statuses raise immediately.

### Projects

- `c.projects:list()` -> `[project]`
- `c.projects:create(name, description?)` -> project. Datadog returns the existing project on a name
  conflict.
- `c.projects:find_or_create(name, description?)` -> project. Lists, matches by name, else creates.

### Datasets

- `c.datasets:create(project_id, name, opts?)` -> dataset. `opts.description`, `opts.metadata`.
- `c.datasets:list(project_id)` -> `[dataset]`
- `c.datasets:versions(project_id, dataset_id)` -> `[version]`. Active versions; a version is
  created each time an experiment references the dataset.
- `c.datasets:append_records(project_id, dataset_id, records, opts?)` -> appended records. Each
  record is `{input, expected_output, metadata}` (a bare string is treated as `input`).
  `input`/`expected_output` are any JSON value. `opts.deduplicate` passes through to Datadog.

### Experiments

- `c.experiments:create(spec)` -> experiment. `spec` carries `project_id` (required), `name`
  (required), and optionally `dataset_id`, `dataset_version`, `description`, `metadata`, `config`,
  `parent_experiment_id`, `ensure_unique`, `run_count`.
- `c.experiments:list(opts?)` -> `[experiment]`. `opts.query` is a table of query parameters.
- `c.experiments:push_event(experiment_id, event)` -> data. Raw `{spans, metrics}` push.
- `c.experiments:push_results(experiment_id, records)` -> data. One span per record plus every
  metric the record carries. A record is
  `{span_id?, trace_id?, name?, project_id?, dataset_id?, duration_s?|duration_ns, start_ns?,
  status?, input?, output?, expected_output?, tags?, error?, metrics = [{label, assessment?,
  score_value?, boolean_value?, categorical_value?, json_value?, reasoning?, metadata?, tags?,
  error?}]}`.
  Missing `span_id`/`trace_id` are generated. Span `meta` carries
  `input`/`output`/`expected_output`/`error` when present.

### Search

- `c:search_spans(opts?)` -> data (also `c.search`). POSTs to the span search endpoint. `opts`
  accepts `from`, `to`, `query`, `trace_id`, `span_id`, `span_kind`, `span_name`, `ml_app`, `tags`
  (or a whole `filter` table), plus `limit`, `cursor`, `sort` (default `-start_ns`),
  `include_attachments`, and `time_offset`.

### Preview status

As of 2026-12-21, Datadog's live API documentation carries no preview banner on the endpoints above
(projects, datasets, records, versions, experiments, experiment events, span search). The LLM
Observability API surface is still evolving upstream, so expect Datadog-side changes. The paths and
payload shapes here follow the current `v1` documentation.

### Arguments

Ids are encoded as one path segment; `""`, `"."` and `".."` are refused. `opts.query` of
`experiments:list` accepts only the endpoint's `filter[...]`, `include[...]` and `page[...]`
parameters.

A 429 is retried for every call; a 5xx only for reads.

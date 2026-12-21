---
category: AI Agents & Workflow
tagline: LLM agent evaluations: YAML task sets, HTTP/A2A/custom adapters, checks and an LLM judge, tracing, stats, and reporters
---

## assay.eval

Runs evaluations of LLM agents as small Assay scripts, in a Job or in CI. You describe tasks and
expectations in YAML (or a Lua table), point the runner at a target adapter, and get back a results
table with per-task checks, pass rates, latency stats, and cost. Checks record through the `check`
builtin (see [check](check.md)), so every failed expectation is reported with its expected and
actual values instead of stopping at the first one.

```lua
local eval = require("assay.eval")
local adapter = eval.http_adapter({
  url = "https://agent.example.com/v1/chat/completions",
  model = "agent-1",
})
local results = eval.run("evals/smoke.yaml", adapter, {
  concurrency = 4,
  timeout_s = 120,
  retries = 2,
  min_pass_rate = 0.9,
})
print(eval.report_markdown(results))
```

### Eval sets

`eval.load(source)` loads a set from a file path or a YAML string and validates it.
`eval.validate(set)` validates a Lua table set in place: each task's `input` is replaced by
normalised `turns`, so validating or running the same set twice is safe. `eval.run(set, ...)`
accepts a table, a path, or a YAML string.

```yaml
name: nightly-smoke
tasks:
  - id: greeting
    input: "Say hello and give the answer to 6 * 7"
    tags: [smoke, fast]
    expect:
      facts:
        - kind: contains
          text: hello
        - kind: numeric
          value: 42
          tolerance: 0.5
  - id: search-flow
    turns:
      - role: user
        content: "Find the assay docs"
      - role: assistant
        content: "Which docs?"
      - role: user
        content: "The HTTP API docs"
    expect:
      tools:
        - name: search
          args_subset: { q: "assay http" }
      tool_equivalents:
        search: [web_search, lookup]
  - id: flaky-known-bug
    input: "…"
    xfail: "agent drops the second tool call"
    expect:
      tools:
        - name: fetch
  - id: not-ready
    input: "…"
    skip: "target not deployed yet"
```

Task fields:

- `id` (required, unique): task identifier.
- `input`: one prompt string, or a turns array. `turns` is the explicit alias; set one or the other.
  Each turn is `{role, content}` (`text` is accepted for `content`).
- `tags`: array of strings, used for per-tag pass rates.
- `skip`: reason string (or `true`). The task does not run.
- `xfail`: reason string (or `true`). The task runs; a failure is an expected failure, and an
  unexpected pass counts against the pass rate.
- `expect`: expectations, below. Unknown fields anywhere in a task or expectation are rejected, so
  typos fail validation instead of being silently ignored.

Expectations:

- `tools`: required tool calls. Each entry sets exactly one of `name` or `any_of` (array of
  acceptable names), plus optional `args_subset`: a table matched recursively as a subset of the
  matched call's `args`. `tool_equivalents` maps a canonical name to alias names that also satisfy a
  `name` expectation.
- `facts`: text facts over the reply text.
  - `{kind: contains, text: "…"}`: substring present.
  - `{kind: regex, pattern: "…"}`: matches, in `regex` builtin syntax.
  - `{kind: numeric, value: 42, tolerance: 0.5}`: some number in the text is within tolerance of
    `value` (default tolerance 0).
- `judge`: `true`, or `{prompt: "…"}` for a custom judge instruction. Needs a judge configured on
  the run (below).
- `code`: a Lua function `function(task, reply, c)` for checks decided in code (files, HTTP,
  Kubernetes, databases). It uses the `check` checker `c` however it likes; raising inside it
  records one failed `code` check. Lua sets only: YAML cannot hold functions.

### Adapters

An adapter is called as `adapter:run(task, ctx)` and returns
`{text, tool_calls = {{name, args}}, timings = {first_token_s, total_s},
usage = {input_tokens, output_tokens, cost_usd}, meta}`
(all but `text` optional). A plain function `adapter(task, ctx)` also works. `ctx` carries
`trace_id`, `span_id`, `traceparent`, `task_id`, `timeout_s`, and `attempt`.

- Custom: any Lua table with a `run` method, or a function. Define it with a colon so `run` receives
  `(self, task, ctx)`.
- `eval.http_adapter(opts)`: POSTs JSON `{model, messages, ...}` to `opts.url`. `opts.model`,
  `opts.headers`, `opts.api_key` (Bearer), `opts.body` (extra fields), `opts.timeout_s`,
  `opts.request_mapper(task, ctx, body) -> body`, and
  `opts.response_mapper(decoded, task, ctx) -> reply` are supported. Replies may be assay-shaped
  (the return shape above) or OpenAI-shaped chat completions (text/tool calls in
  `choices[1].message`, `prompt_tokens`/`completion_tokens` in `usage`). A non-JSON 2xx body is
  treated as plain reply text. The adapter table exposes `model`, which the judge same-model refusal
  reads.
- `eval.a2a_adapter(opts)`: JSON-RPC `message/send` to `opts.url`, with the task turns as text
  parts. Text is read back from a result message's parts or a task's first artifact; `data` parts
  carrying a tool `name` become tool calls.

### LLM judge

`opts.judge` (or `set.judge`) is either a function `judge(task, reply) -> ok, reasoning` (a table
verdict `{pass, reasoning}` also works) or an HTTP config
`{kind = "openai"|"anthropic", url, model, api_key?, headers?, prompt?, timeout_s?}`.
OpenAI-compatible means a chat completions POST at `<url>/chat/completions`; Anthropic means a
messages POST at `<url>/v1/messages` with `x-api-key` and `anthropic-version` headers. The verdict
is read from a JSON `{pass, reasoning}` reply or from PASS/FAIL text.

Two refusals happen before any task runs: a set that needs a judge refuses to run without one, and a
judge whose `model` equals the target model (`opts.target_model`, or `adapter.model`) refuses
outright. A judge HTTP failure records a failed `judge` check for that task.

### Running

`eval.run(set, adapter, opts)` returns the results table. Options:

- `concurrency` (default 1): tasks run in parallel batches when `async.spawn` is available. Results
  always come back in set order.
- `timeout_s`: per-task limit. Built-in adapters pass it as the HTTP timeout; for custom adapters an
  overrun is flagged after the call returns. An overrun is an infrastructure error.
- `retries` (default 0) and `retry_backoff_s` (default 0.5): infrastructure errors (timeouts, 429,
  5xx, connection failures, classified from the error text) are retried with exponential backoff.
  Other adapter errors are not retried. Either way the task ends as `error` with `error_kind` of
  `"infra"` or `"adapter"`, reported apart from task failures.
- `judge`, `target_model`: see above.
- `min_pass_rate`: when the pass rate falls below it, `run` raises (a script exits non-zero), unless
  `min_pass_rate_behavior = "return"` asks for the results table instead.
- `on_task(entry)`: called once per finished entry, in order, before `run` returns.
- `datadog = {client, project_id, dataset_id?, experiment_name?, metadata?}`: pushes the results to
  Datadog (below) and stores the experiment at `results.datadog_experiment`.
- `report_format` + `report_path`: writes `eval.report(results, format)` to a file.

Pass rate is `passed / (passed + failed + errored + xpassed)`; skipped and xfail tasks are outside
the denominator. Each task starts a W3C `traceparent` (`00-<trace_id>-<parent_id>-01`, hex generated
per task), passed to the adapter in `ctx` and kept on the result as `trace_id`, `span_id`, and
`traceparent`; built-in adapters also send it as the `traceparent` HTTP header.

Results shape:
`{name, ok, total, passed, failed, errored, skipped, xfailed, xpassed,
pass_rate, by_tag = {[tag] = {…counts, pass_rate}}, latency = {median_s, p95_s, count},
total_cost_usd, duration_s, tasks = {…}}`.
Each task entry carries `id`, `status` (`pass`, `fail`, `error`, `skipped`, `xfail`, `xpass`),
`tags`, `input`, `attempts`, `latency_s`, `trace_*`, labelled `checks`
(`{name, ok, expected, actual, msg, label}`), `reply` (`{text, tool_calls, timings, usage, meta}`),
and `error`/`error_kind` or `reason` where relevant.

### Reporters and comparison

- `eval.report_json(results)`, `eval.report_markdown(results)`, `eval.report_junit(results)`: render
  one format. `eval.report(results, "json"|"markdown"|"junit")` dispatches.
- `eval.report_datadog(results, client, {project_id, dataset_id?, experiment_name?, metadata?})`:
  creates an experiment through `assay.datadog` and pushes one span per ran task plus an `eval_pass`
  metric and one metric per check (`check:<label>`). Returns the experiment.
- `eval.compare(baseline, candidate)` ->
  `{tasks = {[id] = {baseline_status,
  candidate_status, baseline_latency_s, candidate_latency_s, latency_delta_s, change}},
  regressions, improvements, added, removed, baseline, candidate, pass_rate_delta}`,
  where `change` is `regression`, `improvement`, `unchanged`, `added`, or `removed`.

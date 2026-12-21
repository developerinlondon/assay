---
category: Builtins
tagline: Soft assertions that record every result instead of raising on the first failure
---

## check

Recording counterpart of `assert`. No `require()` needed. Where `assert.*` raises on the first
failure, a checker records every call and never raises, so an eval, smoke test, or health check can
run all of its checks and report expected vs actual for each one.

```lua
local c = check.new("smoke")
c:eq(reply.status, 200)
c:contains(reply.text, "ready")
if not c:ok() then
  log.error(json.encode(c:result()))
end
```

### Creating a checker

- `check.new(name?)` → checker. The optional name is carried into `c:result().name` and used by
  `c:raise()` as the error prefix.

### Verbs

Same verbs and argument order as `assert`. Each call records `{name, ok, expected, actual, msg}` and
returns the checker, so calls chain (`c:eq(a, b):contains(text, sub)`). A bad argument type (for
example `c:gt("a", 1)`) records a failed check with an explanatory `msg` instead of raising.

- `c:eq(a, b, msg?)` — `a == b` (scalars; tables are never equal, as with `assert.eq`)
- `c:ne(a, b, msg?)` — `a ~= b`
- `c:gt(a, b, msg?)` — `a > b`
- `c:lt(a, b, msg?)` — `a < b`
- `c:contains(str, sub, msg?)` — string contains substring
- `c:not_nil(val, msg?)` — value is not `nil` (recorded `expected` is the string `"not nil"`)
- `c:matches(str, pattern, msg?)` — string matches `pattern`, using Lua patterns exactly like
  `assert.matches`

`expected` is the second argument (`b`, the substring, or the pattern) and `actual` is the first.
When no `msg` is given, a failure records a generated one; a pass records `msg` only if you supplied
one. A nil `actual` (a failed `not_nil`) is absent from the record, as in any Lua table.

### Results

- `c:result()` → `{ok, passed, failed, checks = {...}}`, plus `name` when the checker has one.
  `checks` is a snapshot array of the recorded entries in call order.
- `c:ok()` → boolean; true when nothing failed.
- `c:raise()` → raises once with every failure listed (name, expected, actual, msg), or returns
  `true` when all checks passed. For use inside Lua tests that want soft reporting with a hard exit.

`assert.*` is unchanged. A checker is what `assay.eval` grades tasks with; see [eval](eval.md).

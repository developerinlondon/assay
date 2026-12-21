//! Soft assertions: the recording counterpart of `assert`.
//! `check.new(name?)` returns a checker with the same verbs and argument
//! order as `assert`, but each call records `{name, ok, expected, actual,
//! msg}` instead of raising, so every check runs and can be reported.
//! `c:raise()` raises once with every failure listed. `assert.*` is unchanged.

use mlua::{Lua, MultiValue, Table, Value};

use super::assert::{
    extract_string_arg, format_lua_value, lua_string_literal, lua_value_to_f64, lua_values_equal,
};

pub fn register_check(lua: &Lua) -> mlua::Result<()> {
    let check_table = lua.create_table()?;
    let new_fn = lua.create_function(|lua, name: Option<String>| make_checker(lua, name))?;
    check_table.set("new", new_fn)?;
    lua.globals().set("check", check_table)?;
    Ok(())
}

fn make_checker(lua: &Lua, name: Option<String>) -> mlua::Result<Value> {
    let checker = lua.create_table()?;
    if let Some(name) = name {
        checker.set("name", name)?;
    }
    checker.set("_checks", lua.create_table()?)?;

    checker.set("eq", verb(lua, "eq", check_eq)?)?;
    checker.set("ne", verb(lua, "ne", check_ne)?)?;
    checker.set("gt", verb(lua, "gt", check_gt)?)?;
    checker.set("lt", verb(lua, "lt", check_lt)?)?;
    checker.set("contains", verb(lua, "contains", check_contains)?)?;
    checker.set("not_nil", verb(lua, "not_nil", check_not_nil)?)?;
    checker.set("matches", verb(lua, "matches", check_matches)?)?;

    let result_fn = lua.create_function(|lua, args: MultiValue| {
        let checker = self_table(&args)?;
        checker_result(lua, &checker)
    })?;
    checker.set("result", result_fn)?;

    let ok_fn = lua.create_function(|_, args: MultiValue| {
        let checker = self_table(&args)?;
        Ok(Value::Boolean(checker_failed_count(&checker)? == 0))
    })?;
    checker.set("ok", ok_fn)?;

    let raise_fn = lua.create_function(|lua, args: MultiValue| {
        let checker = self_table(&args)?;
        checker_raise(lua, &checker)
    })?;
    checker.set("raise", raise_fn)?;

    Ok(Value::Table(checker))
}

type VerbFn = fn(&Lua, &Table, MultiValue) -> mlua::Result<Value>;

fn verb(lua: &Lua, _name: &'static str, f: VerbFn) -> mlua::Result<mlua::Function> {
    lua.create_function(move |lua, args: MultiValue| {
        let checker = self_table(&args)?;
        let rest: MultiValue = args.into_iter().skip(1).collect::<Vec<_>>().into();
        f(lua, &checker, rest)
    })
}

fn self_table(args: &MultiValue) -> mlua::Result<Table> {
    match args.iter().next() {
        Some(Value::Table(t)) => Ok(t.clone()),
        _ => Err(mlua::Error::runtime(
            "check: method called without a checker (use c:eq(...) etc.)",
        )),
    }
}

/// Append one record; return the checker so calls can chain.
fn record(
    lua: &Lua,
    checker: &Table,
    name: &str,
    ok: bool,
    expected: Value,
    actual: Value,
    msg: Option<String>,
) -> mlua::Result<Value> {
    let checks: Table = checker.get("_checks")?;
    let entry = lua.create_table()?;
    entry.set("name", name)?;
    entry.set("ok", ok)?;
    entry.set("expected", expected)?;
    entry.set("actual", actual)?;
    if let Some(msg) = msg {
        entry.set("msg", msg)?;
    }
    let next = checks.len()? + 1;
    checks.set(next, entry)?;
    Ok(Value::Table(checker.clone()))
}

fn args_from(rest: MultiValue) -> Vec<Value> {
    rest.into_iter().collect()
}

fn check_eq(lua: &Lua, checker: &Table, rest: MultiValue) -> mlua::Result<Value> {
    let mut iter = args_from(rest).into_iter();
    let a = iter.next().unwrap_or(Value::Nil);
    let b = iter.next().unwrap_or(Value::Nil);
    let msg = extract_string_arg(lua, iter.next());
    let ok = lua_values_equal(&a, &b);
    let msg = msg
        .or_else(|| (!ok).then(|| format!("{} != {}", format_lua_value(&a), format_lua_value(&b))));
    record(lua, checker, "eq", ok, b, a, msg)
}

fn check_ne(lua: &Lua, checker: &Table, rest: MultiValue) -> mlua::Result<Value> {
    let mut iter = args_from(rest).into_iter();
    let a = iter.next().unwrap_or(Value::Nil);
    let b = iter.next().unwrap_or(Value::Nil);
    let msg = extract_string_arg(lua, iter.next());
    let ok = !lua_values_equal(&a, &b);
    let msg = msg
        .or_else(|| (!ok).then(|| format!("{} == {}", format_lua_value(&a), format_lua_value(&b))));
    record(lua, checker, "ne", ok, b, a, msg)
}

fn check_gt(lua: &Lua, checker: &Table, rest: MultiValue) -> mlua::Result<Value> {
    check_order(lua, checker, rest, "gt")
}

fn check_lt(lua: &Lua, checker: &Table, rest: MultiValue) -> mlua::Result<Value> {
    check_order(lua, checker, rest, "lt")
}

fn check_order(lua: &Lua, checker: &Table, rest: MultiValue, name: &str) -> mlua::Result<Value> {
    let mut iter = args_from(rest).into_iter();
    let a_raw = iter.next().unwrap_or(Value::Nil);
    let b_raw = iter.next().unwrap_or(Value::Nil);
    let msg = extract_string_arg(lua, iter.next());
    let (a, b) = (
        lua_value_to_f64(a_raw.clone()),
        lua_value_to_f64(b_raw.clone()),
    );
    let (ok, fallback) = match (a, b) {
        (Some(va), Some(vb)) => {
            let passed = if name == "gt" { va > vb } else { va < vb };
            let detail = if name == "gt" {
                format!("{va} is not > {vb}")
            } else {
                format!("{va} is not < {vb}")
            };
            (passed, (!passed).then_some(detail))
        }
        _ => (false, Some("both arguments must be numbers".to_string())),
    };
    record(lua, checker, name, ok, b_raw, a_raw, msg.or(fallback))
}

fn as_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => s.to_str().ok().map(|s| s.to_string()),
        _ => None,
    }
}

fn check_contains(lua: &Lua, checker: &Table, rest: MultiValue) -> mlua::Result<Value> {
    let mut iter = args_from(rest).into_iter();
    let haystack = iter.next().unwrap_or(Value::Nil);
    let needle = iter.next().unwrap_or(Value::Nil);
    let msg = extract_string_arg(lua, iter.next());
    let (ok, fallback) = match (as_string(&haystack), as_string(&needle)) {
        (Some(h), Some(n)) => {
            let passed = h.contains(&n);
            (
                passed,
                (!passed).then(|| format!("{h:?} does not contain {n:?}")),
            )
        }
        _ => (false, Some("both arguments must be strings".to_string())),
    };
    record(
        lua,
        checker,
        "contains",
        ok,
        needle,
        haystack,
        msg.or(fallback),
    )
}

fn check_not_nil(lua: &Lua, checker: &Table, rest: MultiValue) -> mlua::Result<Value> {
    let mut iter = args_from(rest).into_iter();
    let val = iter.next().unwrap_or(Value::Nil);
    let msg = extract_string_arg(lua, iter.next());
    let ok = val != Value::Nil;
    let msg = msg.or_else(|| (!ok).then(|| "value is nil".to_string()));
    record(
        lua,
        checker,
        "not_nil",
        ok,
        Value::String(lua.create_string("not nil")?),
        val,
        msg,
    )
}

fn check_matches(lua: &Lua, checker: &Table, rest: MultiValue) -> mlua::Result<Value> {
    let mut iter = args_from(rest).into_iter();
    let text = iter.next().unwrap_or(Value::Nil);
    let pattern = iter.next().unwrap_or(Value::Nil);
    let msg = extract_string_arg(lua, iter.next());
    let (ok, fallback) = match (as_string(&text), as_string(&pattern)) {
        (Some(t), Some(p)) => {
            let found: Result<bool, mlua::Error> = lua
                .load(format!(
                    "return string.find({}, {}) ~= nil",
                    lua_string_literal(&t),
                    lua_string_literal(&p)
                ))
                .eval();
            match found {
                Ok(true) => (true, None),
                Ok(false) => (false, Some(format!("{t:?} does not match pattern {p:?}"))),
                Err(e) => (false, Some(format!("pattern error: {e}"))),
            }
        }
        _ => (false, Some("both arguments must be strings".to_string())),
    };
    record(lua, checker, "matches", ok, pattern, text, msg.or(fallback))
}

fn checker_checks(checker: &Table) -> mlua::Result<Table> {
    checker.get("_checks")
}

fn checker_failed_count(checker: &Table) -> mlua::Result<i64> {
    let checks = checker_checks(checker)?;
    let mut failed = 0;
    for i in 1..=checks.len()? {
        let entry: Table = checks.get(i)?;
        if !entry.get::<bool>("ok")? {
            failed += 1;
        }
    }
    Ok(failed)
}

fn checker_result(lua: &Lua, checker: &Table) -> mlua::Result<Value> {
    let checks = checker_checks(checker)?;
    let copy = lua.create_table()?;
    let mut passed = 0;
    let mut failed = 0;
    for i in 1..=checks.len()? {
        let entry: Table = checks.get(i)?;
        if entry.get::<bool>("ok")? {
            passed += 1;
        } else {
            failed += 1;
        }
        copy.set(i, entry)?;
    }
    let out = lua.create_table()?;
    out.set("ok", failed == 0)?;
    out.set("passed", passed)?;
    out.set("failed", failed)?;
    out.set("checks", copy)?;
    if let Some(name) = checker.get::<Option<String>>("name")? {
        out.set("name", name)?;
    }
    Ok(Value::Table(out))
}

fn checker_raise(lua: &Lua, checker: &Table) -> mlua::Result<Value> {
    let checks = checker_checks(checker)?;
    let mut lines = Vec::new();
    for i in 1..=checks.len()? {
        let entry: Table = checks.get(i)?;
        if entry.get::<bool>("ok")? {
            continue;
        }
        let name = entry.get::<String>("name").unwrap_or_default();
        let expected = entry.get::<Value>("expected").unwrap_or(Value::Nil);
        let actual = entry.get::<Value>("actual").unwrap_or(Value::Nil);
        let msg = entry.get::<Option<String>>("msg")?;
        let detail = match msg {
            Some(m) => format!(
                "  - {name}: expected {}, actual {} - {m}",
                format_lua_value(&expected),
                format_lua_value(&actual)
            ),
            None => format!(
                "  - {name}: expected {}, actual {}",
                format_lua_value(&expected),
                format_lua_value(&actual)
            ),
        };
        lines.push(detail);
    }
    if lines.is_empty() {
        return Ok(Value::Boolean(true));
    }
    let who = checker
        .get::<Option<String>>("name")?
        .unwrap_or_else(|| "check".to_string());
    let _ = lua;
    Err(mlua::Error::runtime(format!(
        "{who}: {} check(s) failed:\n{}",
        lines.len(),
        lines.join("\n")
    )))
}

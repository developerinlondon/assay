mod common;

use common::run_lua;

#[tokio::test]
async fn test_assert_eq_pass() {
    run_lua(r#"assert.eq(42, 42)"#).await.unwrap();
}

#[tokio::test]
async fn test_assert_eq_fail() {
    let result = run_lua(r#"assert.eq(1, 2, "numbers differ")"#).await;
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("assert.eq failed"), "got: {err}");
    assert!(err.contains("numbers differ"), "got: {err}");
}

#[tokio::test]
async fn test_assert_gt() {
    run_lua(r#"assert.gt(10, 5)"#).await.unwrap();
    assert!(run_lua(r#"assert.gt(5, 10)"#).await.is_err());
}

#[tokio::test]
async fn test_assert_lt() {
    run_lua(r#"assert.lt(5, 10)"#).await.unwrap();
    assert!(run_lua(r#"assert.lt(10, 5)"#).await.is_err());
}

#[tokio::test]
async fn test_assert_contains() {
    run_lua(r#"assert.contains("hello world", "world")"#)
        .await
        .unwrap();
    assert!(run_lua(r#"assert.contains("hello", "xyz")"#).await.is_err());
}

#[tokio::test]
async fn test_assert_not_nil() {
    run_lua(r#"assert.not_nil("something")"#).await.unwrap();
    assert!(run_lua(r#"assert.not_nil(nil)"#).await.is_err());
}

// `check` is the recording counterpart of `assert`: same verbs and argument
// order, but it records instead of raising.

#[tokio::test]
async fn test_check_records_pass_and_fail_without_raising() {
    run_lua(
        r#"
        local c = check.new("demo")
        c:eq(42, 42)
        c:eq(1, 2)
        c:ne(1, 2)
        c:gt(10, 5)
        c:lt(5, 10)
        c:contains("hello world", "world")
        c:not_nil("x")
        c:matches("hello", "^h.*o$")
        local r = c:result()
        assert.eq(r.name, "demo")
        assert.eq(r.ok, false)
        assert.eq(r.passed, 7)
        assert.eq(r.failed, 1)
        assert.eq(#r.checks, 8)
        assert.eq(c:ok(), false)
        local failed = r.checks[2]
        assert.eq(failed.name, "eq")
        assert.eq(failed.ok, false)
        assert.eq(failed.expected, 2)
        assert.eq(failed.actual, 1)
        assert.not_nil(failed.msg)
    "#,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_check_all_pass_result_is_ok() {
    run_lua(
        r#"
        local c = check.new()
        c:eq("a", "a")
        c:not_nil(0)
        local r = c:result()
        assert.eq(r.ok, true)
        assert.eq(r.passed, 2)
        assert.eq(r.failed, 0)
        assert.eq(r.name, nil)
        assert.eq(c:ok(), true)
        assert.eq(c:raise(), true)
    "#,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_check_raise_lists_every_failure() {
    let result = run_lua(
        r#"
        local c = check.new("smoke")
        c:eq(1, 2, "first")
        c:contains("hello", "xyz", "second")
        c:raise()
    "#,
    )
    .await;
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("smoke"), "got: {err}");
    assert!(err.contains("first"), "got: {err}");
    assert!(err.contains("second"), "got: {err}");
    assert!(err.contains("eq"), "got: {err}");
    assert!(err.contains("contains"), "got: {err}");
}

#[tokio::test]
async fn test_check_never_raises_on_bad_argument_types() {
    run_lua(
        r#"
        local c = check.new()
        c:gt("a", 1)
        c:lt(1, nil)
        c:contains(42, "x")
        c:matches("hello", "[")
        c:matches(42, "x")
        local r = c:result()
        assert.eq(r.failed, 5)
        assert.eq(c:ok(), false)
    "#,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn test_check_verbs_chain_and_keep_assert_arg_order() {
    run_lua(
        r#"
        local c = check.new()
        local chained = c:eq(1, 1):ne(1, 2):gt(3, 2)
        assert.eq(chained == c, true)
        local r = c:result()
        assert.eq(r.passed, 3)
        assert.eq(r.checks[3].name, "gt")
        assert.eq(r.checks[3].expected, 2)
        assert.eq(r.checks[3].actual, 3)
    "#,
    )
    .await
    .unwrap();
}

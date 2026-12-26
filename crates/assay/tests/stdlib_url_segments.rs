mod common;

use common::run_lua;

#[tokio::test]
async fn segment_encodes_one_path_segment() {
    let script = r#"
        local url = require("assay.url")
        assert.eq(url.segment("v1.2.3"), "v1.2.3")
        assert.eq(url.segment("..."), "...")
        assert.eq(url.segment(".env"), ".env")
        assert.eq(url.segment("feat/a b"), "feat%2Fa%20b")
        assert.eq(url.segment("a?x=1#f"), "a%3Fx%3D1%23f")
        assert.eq(url.segment("%2e%2e"), "%252e%252e")
        assert.eq(url.segment(42), "42")
    "#;
    run_lua(script).await.unwrap();
}

#[tokio::test]
async fn segment_refuses_values_that_are_not_a_segment() {
    let script = r#"
        local url = require("assay.url")
        for _, v in ipairs({ "", ".", "..", true, {} }) do
            assert.eq(pcall(url.segment, v), false)
        end
        assert.eq(pcall(url.segment, nil), false)
    "#;
    run_lua(script).await.unwrap();
}

#[tokio::test]
async fn id_formats_whole_positive_numbers() {
    let script = r#"
        local url = require("assay.url")
        assert.eq(url.id(5), "5")
        assert.eq(url.id(5.0), "5")
        assert.eq(url.id("42"), "42")
        assert.eq(url.id(8000000000), "8000000000")
    "#;
    run_lua(script).await.unwrap();
}

#[tokio::test]
async fn id_refuses_everything_else() {
    let script = r#"
        local url = require("assay.url")
        local bad = { 0, -1, 1.5, 0 / 0, 1 / 0, 2 ^ 60, "", "0", "1.0", "0x10", " 1", "1e3",
            "1/../2", "99999999999999999999", true, {} }
        for _, v in ipairs(bad) do
            assert.eq(pcall(url.id, v), false)
        end
        assert.eq(pcall(url.id, nil), false)
    "#;
    run_lua(script).await.unwrap();
}

use crate::{answering, refused, run, sent};

const CLICKUP: &str =
    r#"local c = require("assay.clickup").client({ token = "dummy", base_url = BASE })"#;
const PLANE: &str = r#"local c = require("assay.plane").client({ api_key = "dummy",
    workspace = "ws", base_url = BASE })"#;
const DATADOG: &str = r#"local c = require("assay.datadog").client({ api_key = "dummy",
    app_key = "dummy", base_url = BASE, max_retries = 0 })"#;
const TAILSCALE: &str = r#"local c = require("assay.tailscale").client({ client_id = "dummy",
    client_secret = "dummy", base_url = BASE })"#;
const GLEIF: &str = r#"local c = require("assay.gleif").client({ base_url = BASE })"#;
const CH: &str =
    r#"local c = require("assay.companies_house").client({ api_key = "dummy", base_url = BASE })"#;
const BRREG: &str = r#"local c = require("assay.brreg").client({ base_url = BASE })"#;

#[tokio::test]
async fn path_parts_cannot_move_up_the_path() {
    refused(
        CLICKUP,
        "url.segment",
        &[
            r#"c.fields:remove("T1", "..")"#,
            r#"c.tasks:delete("..")"#,
            r#"c.lists:delete(".")"#,
            r#"c.docs:pages("w", "..")"#,
        ],
    )
    .await;
    refused(
        PLANE,
        "url.segment",
        &[
            r#"c.items:delete("P1", "..")"#,
            r#"c.projects:delete("..")"#,
            r#"c.cycles:add_items("P1", "..", {})"#,
        ],
    )
    .await;
    refused(
        DATADOG,
        "url.segment",
        &[
            r#"c.datasets:list("..")"#,
            r#"c.datasets:versions("p", "..")"#,
            r#"c.experiments:push_event("..", {})"#,
        ],
    )
    .await;
}

#[tokio::test]
async fn query_options_outside_a_call_s_list_are_refused() {
    refused(
        CLICKUP,
        "unknown option",
        &[
            r#"c.tasks:list("L1", { token = "other" })"#,
            r#"c.tasks:get("T1", { x = 1 })"#,
            r#"c.spaces:list("1", { x = 1 })"#,
            r#"c.fields:set("T1", "F1", 1, { x = 1 })"#,
            r#"c.docs:search("w", { x = 1 })"#,
            r#"require("assay.clickup").all_tasks(c, "L1", { x = 1 })"#,
        ],
    )
    .await;
    refused(
        PLANE,
        "unknown option",
        &[
            r#"c.projects:list({ api_key = "other" })"#,
            r#"c.items:list("P1", { x = 1 })"#,
            r#"c.members:list({ x = 1 })"#,
        ],
    )
    .await;
    refused(
        DATADOG,
        "unknown option",
        &[r#"c.experiments:list({ query = { api_key = "other" } })"#],
    )
    .await;
}

#[tokio::test]
async fn documented_query_options_still_work() {
    let server = answering(serde_json::json!({})).await;
    run(
        &server,
        &format!(
            r#"do {CLICKUP} c.tasks:list("86.a_b", {{ ["statuses[]"] = "open", include_closed = true }}) end
            do {PLANE} c.items:list("P1", {{ per_page = 5, expand = "state" }}) end
            do {DATADOG} c.experiments:list({{ query = {{ ["filter[project_id]"] = "a&b" }} }}) end"#
        ),
    )
    .await;
    assert_eq!(
        sent(&server).await,
        [
            "GET /v2/list/86.a_b/task?include_closed=true&statuses%5B%5D=open",
            "GET /api/v1/workspaces/ws/projects/P1/work-items/?expand=state&per_page=5",
            "GET /api/v2/llm-obs/v1/experiments?filter%5Bproject_id%5D=a%26b",
        ]
    );
}

#[tokio::test]
async fn tailscale_device_ids_are_one_segment() {
    let server = answering(serde_json::json!({ "access_token": "t" })).await;
    run(
        &server,
        &format!(
            r#"{TAILSCALE}
            for _, call in ipairs({{ "get_device", "authorize_device", "delete_device",
                "set_key_expiry" }}) do
                local ok, err = pcall(c[call], c, "..")
                assert.eq(ok, false)
                assert.contains(tostring(err), "url.segment")
            end
            local ok = pcall(c.set_device_tags, c, "..", {{}})
            assert.eq(ok, false)
            c:get_device("1/../../tailnet/-/keys?x=")"#
        ),
    )
    .await;
    let paths = sent(&server).await;
    assert_eq!(
        paths.last().unwrap(),
        "GET /api/v2/device/1%2F..%2F..%2Ftailnet%2F-%2Fkeys%3Fx%3D"
    );
    assert!(
        paths[..paths.len() - 1]
            .iter()
            .all(|p| p == "POST /api/v2/oauth/token")
    );
}

#[tokio::test]
async fn result_limits_are_whole_numbers_in_range() {
    let calls = |name: &str, big: u32| {
        vec![
            format!(r#"c:{name}("x", {{ limit = "1&q=other" }})"#),
            format!(r#"c:{name}("x", {{ limit = 1.5 }})"#),
            format!(r#"c:{name}("x", {{ limit = {big} }})"#),
        ]
    };
    for (setup, name, big) in [
        (GLEIF, "search", 201),
        (CH, "search", 101),
        (CH, "officers", 101),
        (BRREG, "search", 10001),
    ] {
        let calls = calls(name, big);
        let calls: Vec<&str> = calls.iter().map(String::as_str).collect();
        refused(setup, "", &calls).await;
    }
}

#[tokio::test]
async fn registry_ids_are_one_segment() {
    refused(GLEIF, "url.segment", &[r#"c:get("..")"#]).await;
    refused(
        CH,
        "url.segment",
        &[r#"c:get("..")"#, r#"c:officers("..")"#],
    )
    .await;
    refused(BRREG, "url.segment", &[r#"c:get("..")"#]).await;
}

#[tokio::test]
async fn clayinbox_query_and_path_values_are_encoded() {
    let server = answering(serde_json::json!({ "data": {} })).await;
    run(
        &server,
        r#"local c = require("assay.clayinbox").client({ api_key = "dummy", base_url = BASE })
        c:available("a.example&x=1")
        c:app_password("../../order")
        local value, err = c:app_password("..")
        assert.eq(value, nil)
        assert.eq(err.code, "config")"#,
    )
    .await;
    assert_eq!(
        sent(&server).await,
        [
            "GET /domain/available?domain=a.example%26x%3D1",
            "GET /mailbox/..%2F..%2Forder/app-password",
        ]
    );
}

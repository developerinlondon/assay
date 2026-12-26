use crate::{answering, refused, run, sent};

const CLIENT: &str = r#"local gh = require("assay.github")
    local c = gh.client({ token = "dummy", base_url = BASE })"#;

#[tokio::test]
async fn repository_names_are_validated() {
    refused(
        CLIENT,
        "invalid repo",
        &[
            r#"c.repos:get("o/../../user/keys")"#,
            r#"c.repos:get("../user")"#,
            r#"c.repos:get("o/..")"#,
            r#"c.repos:get("o/.")"#,
            r#"c.repos:get("o/r/forks?x=")"#,
            r#"c.issues:create("o/r/forks?x=", "t", "b")"#,
            r#"c.repos:get("o/r#f")"#,
            r#"c.repos:get("o/%2e%2e")"#,
            r#"c.pulls:list("o o/r")"#,
            r#"c.repos:get(nil)"#,
            r#"gh.latest_release("..", "user/keys?x=", { base_url = BASE })"#,
            r#"gh.latest_release("o", "..", { base_url = BASE })"#,
            r#"c:latest_release("o", "r/../x")"#,
        ],
    )
    .await;
}

#[tokio::test]
async fn numbers_and_run_ids_are_validated() {
    refused(
        CLIENT,
        "url.id",
        &[
            r#"c.pulls:get("o/r", "1/../../x")"#,
            r#"c.pulls:reviews("o/r", "..")"#,
            r#"c.pulls:merge("o/r", "1/../../collaborators/someone?x=")"#,
            r#"c.issues:get("o/r", "1?x=")"#,
            r#"c.issues:create_note("o/r", 0, "b")"#,
            r#"c.runs:get("o/r", "1/logs")"#,
            r#"c.runs:get("o/r", 1.5)"#,
        ],
    )
    .await;
}

#[tokio::test]
async fn query_values_are_encoded() {
    let server = answering(serde_json::json!([])).await;
    run(
        &server,
        &format!(
            r#"{CLIENT}
            c.pulls:list("o/r", {{ state = "open&per_page=100" }})
            c.issues:list("o/r", {{ labels = "help wanted,a#b" }})
            c.runs:list("o/r", {{ branch = "feat/x&status=queued" }})"#
        ),
    )
    .await;
    assert_eq!(
        sent(&server).await,
        [
            "GET /repos/o/r/pulls?state=open%26per_page%3D100",
            "GET /repos/o/r/issues?labels=help%20wanted%2Ca%23b",
            "GET /repos/o/r/actions/runs?branch=feat%2Fx%26status%3Dqueued",
        ]
    );
}

#[tokio::test]
async fn unusual_valid_names_still_work() {
    let server = answering(serde_json::json!({})).await;
    run(
        &server,
        &format!(
            r#"{CLIENT}
            c.repos:get("my-org/.github")
            c.repos:get("o.o/a_b.c-d...")
            c.pulls:get("o/r", 5.0)
            c.runs:get("o/r", "8000000000")"#
        ),
    )
    .await;
    assert_eq!(
        sent(&server).await,
        [
            "GET /repos/my-org/.github",
            "GET /repos/o.o/a_b.c-d...",
            "GET /repos/o/r/pulls/5",
            "GET /repos/o/r/actions/runs/8000000000",
        ]
    );
}

#[tokio::test]
async fn latest_release_on_a_client_uses_the_client_only() {
    let server = answering(serde_json::json!({ "tag_name": "v1.0.0" })).await;
    run(
        &server,
        &format!(
            r#"{CLIENT}
            assert.eq(c:latest_release("o", "r").version, "1.0.0")
            local ok = pcall(c.latest_release, c, "o", "r", {{ token = "other" }})
            assert.eq(ok, false)
            ok = pcall(c.latest_release, c, "o", "r", {{ base_url = "http://127.0.0.1:1" }})
            assert.eq(ok, false)"#
        ),
    )
    .await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].headers["authorization"], "Bearer dummy");
}

#[tokio::test]
async fn temporary_clone_tokens_are_removed_at_every_depth() {
    let repo = serde_json::json!({ "name": "r", "temp_clone_token": "dummy-secret" });
    let reply = serde_json::json!({
        "temp_clone_token": "dummy-secret",
        "tag_name": "v1",
        "head": { "repo": { "temp_clone_token": "dummy-secret", "parent": repo } },
        "workflow_runs": [{ "head_repository": repo }],
    });
    let server = answering(reply).await;
    run(
        &server,
        &format!(
            r#"{CLIENT}
            for _, reply in ipairs({{
                c.repos:get("o/r"), c.pulls:get("o/r", 1), c.pulls:list("o/r"),
                c.issues:list("o/r"), c.issues:get("o/r", 1), c.issues:create("o/r", "t", "b"),
                c.runs:list("o/r"), c.runs:get("o/r", 1), c.pulls:merge("o/r", 1),
                c:graphql("query"), c:latest_release("o", "r"),
                gh.latest_release("o", "r", {{ base_url = BASE }}),
            }}) do
                local text = json.encode(reply)
                if text:find("dummy-secret", 1, true) then error(text) end
                assert.eq(reply.head.repo.parent.name, "r")
            end"#
        ),
    )
    .await;
}

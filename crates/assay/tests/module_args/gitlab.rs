use crate::{answering, refused, run, sent};

const CLIENT: &str = r#"local c = require("assay.gitlab").client(BASE, { token = "dummy" })"#;

#[tokio::test]
async fn ids_are_validated() {
    refused(
        CLIENT,
        "url.id",
        &[
            r#"c.merge_requests:get("g/p", "1/../../releases/v1/downloads/bin/x")"#,
            r#"c.merge_requests:get("g/p", "1/../../deploy_tokens?x=")"#,
            r#"c.merge_requests:update("g/p", "1/../../hooks/5", {})"#,
            r#"c.merge_requests:merge("g/p", "..")"#,
            r#"c.merge_requests:approve("g/p", "1?x=")"#,
            r#"c.merge_requests:changes("g/p", "x")"#,
            r#"c.merge_requests:notes("g/p", -1)"#,
            r#"c.merge_requests:create_note("g/p", 1.5, "b")"#,
            r#"c.pipelines:get("g/p", "..")"#,
            r#"c.pipelines:cancel("g/p", "..")"#,
            r#"c.pipelines:retry("g/p", "..")"#,
            r#"c.pipelines:delete("g/p", "..")"#,
            r#"c.pipelines:jobs("g/p", "..")"#,
            r#"c.jobs:get("g/p", "..")"#,
            r#"c.jobs:retry("g/p", "..")"#,
            r#"c.jobs:cancel("g/p", "..")"#,
            r#"c.jobs:log("g/p", "..")"#,
            r#"c.issues:get("g/p", "..")"#,
            r#"c.issues:update("g/p", "..", {})"#,
            r#"c.issues:notes("g/p", "..")"#,
            r#"c.issues:create_note("g/p", "..", "b")"#,
            r#"c.registry:tags("g/p", "..")"#,
            r#"c.registry:tag("g/p", "..", "v1")"#,
            r#"c.registry:delete_tag("g/p", "..", "v1")"#,
            r#"c.hooks:get("g/p", "..")"#,
            r#"c.hooks:update("g/p", "..", {})"#,
            r#"c.hooks:delete("g/p", "..")"#,
            r#"c.environments:get("g/p", "..")"#,
            r#"c.deploy_tokens:delete("g/p", "..")"#,
            r#"c.projects:get(0)"#,
        ],
    )
    .await;
}

#[tokio::test]
async fn names_that_are_not_one_path_segment_are_refused() {
    refused(
        CLIENT,
        "url.segment",
        &[
            r#"c.releases:delete("g/p", "..")"#,
            r#"c.releases:update("g/p", "..", { name = "n" })"#,
            r#"c.releases:get("g/p", "")"#,
            r#"c.tags:get("g/p", ".")"#,
            r#"c.tags:delete("g/p", "..")"#,
            r#"c.branches:get("g/p", "..")"#,
            r#"c.branches:delete("g/p", nil)"#,
            r#"c.registry:delete_tag("g/p", 5, "..")"#,
            r#"c.registry:tag("g/p", 5, "")"#,
            r#"c.commits:get("g/p", "..")"#,
            r#"c.commits:cherry_pick("g/p", "..", {})"#,
            r#"c.files:get("g/p", "..")"#,
            r#"c.files:raw("g/p", "..")"#,
            r#"c.files:create("g/p", "..", {})"#,
            r#"c.files:update("g/p", "..", {})"#,
            r#"c.files:delete("g/p", "..", {})"#,
            r#"c.projects:get("..")"#,
            r#"c.issues:list("..")"#,
            r#"c.groups:get("..")"#,
            r#"c.groups:projects("")"#,
        ],
    )
    .await;
}

#[tokio::test]
async fn options_outside_a_function_s_list_are_refused() {
    refused(
        CLIENT,
        "unknown option",
        &[
            r#"c.issues:list("g/p", { private_token = "other" })"#,
            r#"c.issues:list(nil, { job_token = "other" })"#,
            r#"c.projects:list({ sudo = "root" })"#,
            r#"c.projects:list({ ["not[private_token]"] = "other" })"#,
            r#"c.projects:list({ ["private_token[]"] = "other" })"#,
            r#"c.files:get("g/p", "a", { private_token = "other" })"#,
            r#"c.files:raw("g/p", "a", { private_token = "other" })"#,
            r#"c.files:create("g/p", "a", { sudo = 1 })"#,
            r#"c.files:update("g/p", "a", { sudo = 1 })"#,
            r#"c.files:delete("g/p", "a", { sudo = 1 })"#,
            r#"c.repository:tree("g/p", { access_token = "other" })"#,
            r#"c.commits:list("g/p", { sudo = 1 })"#,
            r#"c.commits:create("g/p", { sudo = 1 })"#,
            r#"c.commits:cherry_pick("g/p", "abc", { sudo = 1 })"#,
            r#"c.branches:list("g/p", { sudo = 1 })"#,
            r#"c.branches:create("g/p", { sudo = 1 })"#,
            r#"c.tags:list("g/p", { sudo = 1 })"#,
            r#"c.tags:create("g/p", { sudo = 1 })"#,
            r#"c.merge_requests:list("g/p", { sudo = 1 })"#,
            r#"c.merge_requests:create("g/p", { private_token = "other" })"#,
            r#"c.merge_requests:update("g/p", 1, { sudo = 1 })"#,
            r#"c.merge_requests:merge("g/p", 1, { sudo = 1 })"#,
            r#"c.merge_requests:notes("g/p", 1, { sudo = 1 })"#,
            r#"c.pipelines:list("g/p", { sudo = 1 })"#,
            r#"c.pipelines:create("g/p", { sudo = 1 })"#,
            r#"c.pipelines:jobs("g/p", 1, { sudo = 1 })"#,
            r#"c.jobs:list("g/p", { sudo = 1 })"#,
            r#"c.releases:list("g/p", { sudo = 1 })"#,
            r#"c.releases:create("g/p", { sudo = 1 })"#,
            r#"c.releases:update("g/p", "v1", { tag_name = "v2" })"#,
            r#"c.issues:create("g/p", { sudo = 1 })"#,
            r#"c.issues:update("g/p", 1, { sudo = 1 })"#,
            r#"c.issues:notes("g/p", 1, { sudo = 1 })"#,
            r#"c.groups:list({ sudo = 1 })"#,
            r#"c.groups:projects("g", { sudo = 1 })"#,
            r#"c.hooks:create("g/p", { sudo = 1 })"#,
            r#"c.hooks:update("g/p", 1, { sudo = 1 })"#,
            r#"c.users:list({ sudo = 1 })"#,
            r#"c.environments:list("g/p", { sudo = 1 })"#,
            r#"c.deploy_tokens:create("g/p", { sudo = 1 })"#,
        ],
    )
    .await;
}

#[tokio::test]
async fn unusual_valid_values_still_work() {
    let server = answering(serde_json::json!({})).await;
    run(
        &server,
        &format!(
            r#"{CLIENT}
            c.projects:get("group/sub.group/my.project")
            c.projects:get(42.0)
            c.branches:get("g/p", "feature/a.b..c")
            c.files:get("g/p", "docs/My File (v2).md")
            c.releases:get("g/p", "v1.0.0+build/1")
            c.commits:get("g/p", "HEAD~1")
            c.groups:get("top/sub")
            c.merge_requests:get("g/p", "7")
            c.issues:list("g/p", {{ ["not[labels]"] = "a b", ["iids[]"] = 3, page = 2 }})
            c.projects:list({{ search = "x&sudo=1" }})"#
        ),
    )
    .await;
    assert_eq!(
        sent(&server).await,
        [
            "GET /api/v4/projects/group%2Fsub.group%2Fmy.project",
            "GET /api/v4/projects/42",
            "GET /api/v4/projects/g%2Fp/repository/branches/feature%2Fa.b..c",
            "GET /api/v4/projects/g%2Fp/repository/files/docs%2FMy%20File%20%28v2%29.md?ref=main",
            "GET /api/v4/projects/g%2Fp/releases/v1.0.0%2Bbuild%2F1",
            "GET /api/v4/projects/g%2Fp/repository/commits/HEAD~1",
            "GET /api/v4/groups/top%2Fsub",
            "GET /api/v4/projects/g%2Fp/merge_requests/7",
            "GET /api/v4/projects/g%2Fp/issues?iids%5B%5D=3&not%5Blabels%5D=a%20b&page=2",
            "GET /api/v4/projects?search=x%26sudo%3D1",
        ]
    );
}

#[tokio::test]
async fn documented_options_are_accepted() {
    let server = answering(serde_json::json!({})).await;
    run(
        &server,
        &format!(
            r#"{CLIENT}
            c.hooks:create("g/p", {{ url = "https://example.com", token = "hook", push_events = true }})
            c.pipelines:create("g/p", {{ ref = "main", variables = {{ {{ key = "a", value = "b" }} }} }})
            c.releases:create("g/p", {{ tag_name = "v1", assets = {{ links = {{}} }} }})
            c.commits:create("g/p", {{ branch = "b", commit_message = "m", start_branch = "main",
                actions = {{ {{ action = "create", file_path = "a", content = "c" }} }} }})
            c.merge_requests:merge("g/p", 1, {{ squash = true, should_remove_source_branch = true }})
            c.users:list({{ username = "u", per_page = 1 }})"#
        ),
    )
    .await;
    assert_eq!(sent(&server).await.len(), 6);
}

#[tokio::test]
async fn runner_tokens_are_removed_at_every_depth() {
    let reply = serde_json::json!({
        "runners_token": "dummy-secret",
        "name": "p",
        "shared_with": [{ "runners_token": "dummy-secret" }],
        "projects": [{ "runners_token": "dummy-secret" }],
    });
    let server = answering(reply).await;
    run(
        &server,
        &format!(
            r#"{CLIENT}
            for _, reply in ipairs({{
                c.projects:get(1), c.projects:list(), c.groups:get(1), c.groups:list(),
                c.groups:projects(1), c.issues:create("g/p", {{}}), c.issues:update("g/p", 1, {{}}),
                c.releases:delete("g/p", "v1"),
            }}) do
                local text = json.encode(reply)
                if text:find("dummy-secret", 1, true) then error(text) end
                assert.eq(reply.name, "p")
            end"#
        ),
    )
    .await;
}

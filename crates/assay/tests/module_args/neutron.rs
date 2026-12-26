use crate::{answering, refused, run, sent};

const CLIENT: &str = r#"local c = require("assay.neutron").client(BASE, { token = "dummy" })"#;

#[tokio::test]
async fn neutron_ids_are_one_path_segment() {
    refused(
        CLIENT,
        "url.segment",
        &[
            r#"c.agents:update("..", {})"#,
            r#"c.agents:delete("..")"#,
            r#"c.secrets:set("..", {})"#,
            r#"c.secrets:value("..")"#,
            r#"c.secrets:delete("")"#,
            r#"c.connections:set("..", {})"#,
            r#"c.connections:delete(".")"#,
            r#"c.resources:update("..", {})"#,
            r#"c.resources:delete("..")"#,
            r#"c.roles:member("..", "a@example.com", "add")"#,
            r#"c.roles:delete("..")"#,
            r#"c.tokens:revoke("..")"#,
            r#"c.crm.campaigns:delete("..")"#,
            r#"c.crm.suppressions:lift("email", "..")"#,
            r#"c.work.items:unrelate("I", "..", "blocks")"#,
            r#"c.work.labels:delete(nil)"#,
        ],
    )
    .await;
}

#[tokio::test]
async fn neutron_ids_and_timestamps_are_encoded() {
    let server = answering(serde_json::json!({})).await;
    run(
        &server,
        &format!(
            r#"{CLIENT}
            c.roles:delete("x/../../secrets/K")
            c.agents:delete("a?b=1")
            c.tokens:revoke("my token")
            c.usage:get({{ from = "2026-01-01T00:00:00+01:00", to = "x&y=1" }})"#
        ),
    )
    .await;
    assert_eq!(
        sent(&server).await,
        [
            "DELETE /api/admin/roles/x%2F..%2F..%2Fsecrets%2FK",
            "DELETE /api/admin/agents/a%3Fb%3D1",
            "DELETE /api/admin/tokens/my%20token",
            "GET /api/admin/usage?from=2026-01-01T00%3A00%3A00%2B01%3A00&to=x%26y%3D1",
        ]
    );
}

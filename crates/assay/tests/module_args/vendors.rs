use crate::{answering, refused, run, sent};

const APIFY: &str =
    r#"local c = require("assay.apify").client({ token = "dummy", base_url = BASE })"#;
const BETTERCONTACT: &str = r#"local gate = require("assay.lead_provider").gate(
        { approve = function() return true end, meter = function() end })
    local c = require("assay.bettercontact").client(gate, { api_key = "dummy", base_url = BASE })"#;

/// A Gmail or Calendar client with throwaway credential files.
fn google(module: &str, dir: &std::path::Path) -> String {
    let credentials = dir.join("credentials.json");
    let token = dir.join("token.json");
    std::fs::write(
        &credentials,
        r#"{"installed":{"client_id":"dummy","client_secret":"dummy"}}"#,
    )
    .unwrap();
    std::fs::write(
        &token,
        r#"{"access_token":"dummy","refresh_token":"dummy"}"#,
    )
    .unwrap();
    format!(
        r#"local c = require("assay.{module}").client({{ credentials_file = "{}",
            token_file = "{}", api_base = BASE }})"#,
        credentials.display(),
        token.display()
    )
}

#[tokio::test]
async fn vendor_ids_are_one_segment() {
    refused(
        APIFY,
        "url.segment",
        &[
            r#"c:run_status("..")"#,
            r#"c:abort("..")"#,
            r#"c:dataset_items("..")"#,
            r#"c:start("..", {}, { max_total_charge_usd = 1 })"#,
        ],
    )
    .await;
    refused(BETTERCONTACT, "url.segment", &[r#"c:result("..")"#]).await;
    let dir = tempfile::tempdir().unwrap();
    refused(
        &google("gmail", dir.path()),
        "url.segment",
        &[r#"c.messages:get("..")"#, r#"c.messages:reply("..", {})"#],
    )
    .await;
    refused(
        &google("gcal", dir.path()),
        "url.segment",
        &[
            r#"c.events:get("..")"#,
            r#"c.events:update("..", {})"#,
            r#"c.events:delete("..")"#,
        ],
    )
    .await;
}

#[tokio::test]
async fn google_query_values_are_encoded() {
    let server = answering(serde_json::json!({})).await;
    let dir = tempfile::tempdir().unwrap();
    let gmail = google("gmail", dir.path());
    let gcal = google("gcal", dir.path());
    run(
        &server,
        &format!(
            r#"do {gmail} c.messages:search("is:unread&maxResults=500")
                c.messages:get("a/../b", {{ format = "full&x=1" }}) end
            do {gcal} c.events:list({{ q = "a&key=b", timeMin = "2026-01-01T00:00:00+01:00" }}) end"#
        ),
    )
    .await;
    assert_eq!(
        sent(&server).await,
        [
            "GET /gmail/v1/users/me/messages?q=is%3Aunread%26maxResults%3D500&maxResults=10",
            "GET /gmail/v1/users/me/messages/a%2F..%2Fb?format=full%26x%3D1",
            "GET /calendar/v3/calendars/primary/events?timeMin=2026-01-01T00%3A00%3A00%2B01%3A00&q=a%26key%3Db",
        ]
    );
}

#[tokio::test]
async fn salesforge_mailbox_replies_carry_no_vendor_row() {
    let row = serde_json::json!({
        "id": "mbx_1", "address": "a@example.test", "status": "active",
        "extra": "dummy-secret",
    });
    let server = answering(serde_json::json!({ "data": [row], "total": 1 })).await;
    run(
        &server,
        r#"local sf = require("assay.salesforge")
        local c = sf.client({ api_key = "dummy", workspace_id = "wks_1", base_url = BASE })
        local rows = c:mailboxes()
        assert.eq(rows[1].address, "a@example.test")
        assert.eq(rows[1].raw, nil)
        assert.eq(sf.map_internal_box({ address = "a@example.test" }).raw, nil)"#,
    )
    .await;
}

#[tokio::test]
async fn edgar_index_rows_can_be_limited() {
    let index = serde_json::json!({
        "0": { "cik_str": 1, "ticker": "A", "title": "Acme A" },
        "1": { "cik_str": 2, "ticker": "B", "title": "Acme B" },
    });
    let server = answering(index).await;
    run(
        &server,
        r#"local c = require("assay.edgar").client({ user_agent = "t t@example.com",
            www_url = BASE })
        assert.eq(#c:tickers({ limit = 1 }), 1)
        assert.eq(#c:tickers(), 2)
        assert.eq(#c:tickers({ limit = 50 }), 2)
        assert.eq(#c:find("acme", { limit = 1 }), 1)
        assert.eq(#c:find("acme"), 2)
        for _, limit in ipairs({ 0, -1, 1.5, "x" }) do
            assert.eq(pcall(c.tickers, c, { limit = limit }), false)
        end"#,
    )
    .await;
}

#[tokio::test]
async fn jev_attempts_are_capped() {
    let calls: Vec<String> = ["11", "1.5", "1 / 0", "0 / 0"]
        .iter()
        .map(|n| format!(r#"c:system_one("x", {{ q = 1 }}, {{ attempts = {n} }})"#))
        .collect();
    let calls: Vec<&str> = calls.iter().map(String::as_str).collect();
    refused(
        r#"local c = require("assay.jev").client({ api_key = "dummy", base_url = BASE })"#,
        "at most 10",
        &calls,
    )
    .await;
}

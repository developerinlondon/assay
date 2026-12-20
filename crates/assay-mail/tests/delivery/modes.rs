//! CloudEvents content modes per endpoint and the last-delivery status.

use super::*;

async fn register_mode(l: &Lab, mode: Option<&str>, kind: &str) -> common::Reply {
    let mut body = json!({ "kind": kind, "url": l.rx.url });
    if let Some(mode) = mode {
        body["cloudevents_mode"] = json!(mode);
    }
    l.world
        .call(
            Who::Token(&l.ada),
            "PUT",
            &format!("/endpoints/{}", l.ada),
            Some(body),
        )
        .await
}

#[tokio::test]
async fn binary_mode_sends_data_as_json_with_ce_headers_and_the_same_signature() {
    let l = lab().await;
    let reg = register_mode(&l, Some("binary"), "webhook").await;
    assert_eq!(reg.status, StatusCode::CREATED, "{:?}", reg.body);
    assert_eq!(reg.body["cloudevents_mode"], "binary");
    let secret = reg.body["secret"].as_str().unwrap().to_string();
    let id = l.send("secret body").await;
    assert_eq!(l.drain().await, 1);

    let hits = l.rx.hits();
    let hit = &hits[0];
    assert_eq!(hit.header("content-type"), "application/json");
    assert_eq!(hit.header("ce-specversion"), "1.0");
    assert_eq!(hit.header("ce-type"), "rs.neutronid.message.received");
    assert_eq!(
        hit.header("webhook-id"),
        format!("msg_{}", hit.header("ce-id"))
    );
    assert!(!hit.header("ce-source").is_empty());
    let data = hit.json();
    assert_eq!(data["messageId"], id.as_str());
    assert_eq!(
        data["type"], "rs.neutronid.message.received",
        "body keeps a top-level type"
    );
    assert!(
        data.get("specversion").is_none(),
        "attributes leave the body"
    );
    let raw = String::from_utf8_lossy(&hit.body);
    assert!(!raw.contains("secret body"));
    assert!(verifies(&secret, hit), "signature covers the binary body");
}

#[tokio::test]
async fn structured_stays_the_default_and_modes_are_webhook_only() {
    let l = lab().await;
    let reg = register_mode(&l, None, "webhook").await;
    assert_eq!(reg.body["cloudevents_mode"], "structured");
    l.send("hello").await;
    l.drain().await;
    assert_eq!(
        l.rx.hits()[0].header("content-type"),
        "application/cloudevents+json"
    );
    assert!(
        l.rx.hits()[0].json()["type"].is_string(),
        "structured body has a top-level type"
    );
    for (mode, kind) in [(Some("binary"), "a2a"), (Some("batch"), "webhook")] {
        let r = register_mode(&l, mode, kind).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{mode:?} {kind}");
    }
}

#[tokio::test]
async fn the_endpoint_view_reports_the_newest_delivery() {
    let l = lab().await;
    register_mode(&l, Some("binary"), "webhook").await;
    let path = format!("/endpoints/{}", l.ada);
    let before = l.world.call(Who::Token(&l.ada), "GET", &path, None).await;
    assert_eq!(before.body["last_delivery"], Value::Null);
    l.send("hello").await;
    l.drain().await;
    let after = l.world.call(Who::Token(&l.ada), "GET", &path, None).await;
    assert_eq!(after.body["last_delivery"]["state"], "delivered");
    assert_eq!(after.body["last_delivery"]["http_status"], 200);
    assert!(after.body.get("secret").is_none());
}

#[test]
fn binary_headers_are_percent_encoded() {
    let (headers, body) = assay_mail::delivery::payload::binary_mode(&json!({
        "specversion": "1.0", "id": "j1", "subject": "Grüße \"x\" 100%",
        "datacontenttype": "application/json", "data": { "a": 1 },
    }));
    let get = |n: &str| headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
    assert_eq!(
        get("ce-subject").unwrap(),
        "Gr%C3%BC%C3%9Fe%20%22x%22%20100%25"
    );
    assert_eq!(get("content-type").unwrap(), "application/json");
    assert!(get("ce-data").is_none() && get("ce-datacontenttype").is_none());
    assert_eq!(body, json!({ "a": 1 }), "no type attribute, nothing added");
}

#[tokio::test]
async fn an_mcp_agent_sets_and_reads_only_its_own_endpoint() {
    let l = lab().await;
    let agent = l.world.connect_mcp_agent("usr_a", "Claude").await;
    let set = l
        .world
        .tool(
            &agent.token,
            "set_delivery_endpoint",
            json!({ "kind": "webhook", "url": l.rx.url, "cloudevents_mode": "binary" }),
        )
        .await;
    assert_eq!(set["isError"], false, "{set}");
    let view = &set["structuredContent"];
    assert_eq!(view["did"], agent.did.as_str());
    assert_eq!(view["cloudevents_mode"], "binary");
    assert!(
        view["secret"]
            .as_str()
            .is_some_and(|s| s.starts_with("whsec_"))
    );

    let got = l
        .world
        .tool(&agent.token, "get_delivery_endpoint", json!({}))
        .await;
    assert_eq!(got["structuredContent"]["url"], l.rx.url.as_str());
    assert!(got["structuredContent"].get("secret").is_none());

    let other = l
        .world
        .tool(
            &agent.token,
            "set_delivery_endpoint",
            json!({ "kind": "webhook", "url": l.rx.url, "did": l.ada }),
        )
        .await;
    assert_eq!(other["isError"], true, "no way to name another DID");
    let ada = l
        .world
        .call(
            Who::Token(&l.ada),
            "GET",
            &format!("/endpoints/{}", l.ada),
            None,
        )
        .await;
    assert_eq!(ada.status, StatusCode::NOT_FOUND);
}

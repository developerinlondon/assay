//! Grant tools over MCP: scope-gated, about the caller only, and unable to
//! grant anything.

mod common;

use assay_mail::MailLimits;
use common::{Who, World};
use serde_json::{Value, json};

fn ok(r: &Value) -> &Value {
    assert_eq!(r["isError"], false, "{r}");
    &r["structuredContent"]
}

#[tokio::test]
async fn grant_tools_need_the_grants_scope_and_never_self_grant() {
    let world = World::with_mcp(MailLimits::default()).await;
    world.add_owner("usr_a", "nayeem").await;
    let paul = world.add_agent("usr_a", "paul00000001", "Paul").await;
    let agent = world.connect_mcp_agent("usr_a", "Claude").await;

    let no_scope = world.tool(&agent.token, "grants_list", json!({})).await;
    assert_eq!(no_scope["isError"], true, "mail scope alone is not enough");

    let token = world.mint_mcp_token(&agent.did, &["mail", "grants"]).await;
    let described = world.tool(&token, "grants_describe", json!({})).await;
    assert!(
        ok(&described)["presets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "messaging_peer")
    );

    let before = world
        .tool(&token, "access_check", json!({ "to": paul }))
        .await;
    let before = ok(&before)["allowed"].as_bool().unwrap();

    let me = world
        .tool(&token, "grant_request", json!({ "to": agent.did }))
        .await;
    assert_eq!(me["isError"], true, "no request to yourself");
    let asked = world
        .tool(
            &token,
            "grant_request",
            json!({ "to": paul, "reason": "status pings" }),
        )
        .await;
    assert_eq!(ok(&asked)["status"], "pending");
    let after = world
        .tool(&token, "access_check", json!({ "to": paul }))
        .await;
    assert_eq!(
        ok(&after)["allowed"].as_bool().unwrap(),
        before,
        "a request grants nothing"
    );

    world.allow(&paul, World::agent_subject(&agent.did)).await;
    let listed = world.tool(&token, "grants_list", json!({})).await;
    let outgoing = ok(&listed)["outgoing"].as_array().unwrap().clone();
    assert!(
        outgoing
            .iter()
            .any(|g| g["object"] == format!("agentid_agent:{paul}")),
        "{outgoing:?}"
    );
    let _ = Who::Token(&token);
}

#[tokio::test]
async fn grants_list_says_when_it_stopped_short() {
    let world = World::with_mcp(MailLimits::default()).await;
    world.add_owner("usr_a", "nayeem").await;
    let agent = world.connect_mcp_agent("usr_a", "Claude").await;
    let token = world.mint_mcp_token(&agent.did, &["mail", "grants"]).await;
    let z = world.auth.zanzibar.as_ref().unwrap();
    let object = assay_auth::zanzibar::ObjectRef::new("agentid_agent", &agent.did);
    for i in 0..1001 {
        let sender = World::agent_subject(&format!("did:s{i:04}"));
        z.set_grant(
            &assay_auth::zanzibar::Tuple::direct(object.clone(), "message_send", sender),
            None,
        )
        .await
        .unwrap();
    }
    let listed = world.tool(&token, "grants_list", json!({})).await;
    let listed = ok(&listed);
    assert_eq!(listed["truncated"], true, "{}", listed["truncated"]);
    assert!(listed["incoming"].as_array().unwrap().len() >= 1000);
}

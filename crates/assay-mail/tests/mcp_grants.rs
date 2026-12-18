//! Grant tools over MCP: scope-gated, about the caller only, and unable to
//! grant anything.

mod common;

use assay_mail::MailLimits;
use common::mcp::Framing;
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

#[tokio::test]
async fn admin_tools_are_for_admin_agents_only_and_run_the_console_functions() {
    let world = World::with_mcp(MailLimits::default()).await;
    world.add_owner("usr_a", "nayeem").await;
    let paul = world.add_agent("usr_a", "paul00000001", "Paul").await;
    let agent = world.connect_mcp_agent("usr_a", "Claude").await;
    let names = |r: &Value| -> Vec<String> {
        r["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str().map(str::to_string))
            .collect()
    };
    let list = world
        .rpc(&agent.token, Framing::Legacy, "tools/list", json!({}))
        .await;
    assert!(
        !names(&list.body).iter().any(|n| n.starts_with("admin_")),
        "a non-admin agent sees no admin tools"
    );
    let refused = world
        .tool(
            &agent.token,
            "admin_agent_edit",
            json!({ "id": paul, "display_name": "Nope" }),
        )
        .await;
    assert_eq!(refused["isError"], true, "{refused}");

    let console = world.auth.console.as_ref().unwrap();
    console
        .put_member("usr_a", &agent.did, "admin", 1.0)
        .await
        .unwrap();
    let list = world
        .rpc(&agent.token, Framing::Legacy, "tools/list", json!({}))
        .await;
    assert!(names(&list.body).contains(&"admin_agent_edit".to_string()));

    let agents = world
        .tool(&agent.token, "admin_agents_list", json!({}))
        .await;
    assert!(
        ok(&agents)["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["did"] == paul.as_str())
    );
    let edited = world
        .tool(
            &agent.token,
            "admin_agent_edit",
            json!({ "id": paul, "display_name": "Paul Prime", "role": "writer", "runs_on": "lab" }),
        )
        .await;
    assert_eq!(ok(&edited)["name"], "Paul Prime");
    assert_eq!(ok(&edited)["role"], "writer");
    assert_eq!(ok(&edited)["runs_on"], "lab");

    let set = world
        .tool(
            &agent.token,
            "admin_messaging_default_set",
            json!({ "agent_messaging_default": "deny" }),
        )
        .await;
    assert_eq!(ok(&set)["agent_messaging_default"], "deny");
    let policy = world
        .tool(&agent.token, "admin_messaging_policy_get", json!({}))
        .await;
    assert_eq!(ok(&policy)["agent_messaging_default"], "deny");

    let invite = world
        .tool(
            &agent.token,
            "admin_invite_create",
            json!({ "role": "member" }),
        )
        .await;
    assert_eq!(ok(&invite)["created_by"], agent.did.as_str());
    let admin_invite = world
        .tool(
            &agent.token,
            "admin_invite_create",
            json!({ "role": "admin" }),
        )
        .await;
    assert_eq!(
        admin_invite["isError"], true,
        "an admin agent cannot invite an admin"
    );
    let actors: Vec<String> = sqlx::query_scalar(
        "SELECT actor FROM auth.tenant_audit WHERE action = 'agent.edited' AND tenant_id = 'usr_a'",
    )
    .fetch_all(&world.pool)
    .await
    .unwrap();
    assert_eq!(
        actors,
        vec![agent.did.clone()],
        "the agent's DID is the actor"
    );

    console.delete_member("usr_a", &agent.did).await.unwrap();
    let demoted = world
        .tool(&agent.token, "admin_agents_list", json!({}))
        .await;
    assert_eq!(demoted["isError"], true, "demotion takes effect at once");
}

//! Grant tools over MCP: scope-gated, about the caller only, and unable to
//! grant anything.

mod common;

use assay_mail::MailLimits;
use common::mcp::{Framing, McpAgent};
use common::{Who, World};
use serde_json::{Value, json};

/// usr_a's Org with agent Paul and an MCP-connected agent, Claude.
async fn owner_paul_and_claude() -> (World, String, McpAgent) {
    let world = World::with_mcp(MailLimits::default()).await;
    world.add_owner("usr_a", "nayeem").await;
    let paul = world.add_agent("usr_a", "paul00000001", "Paul").await;
    let agent = world.connect_mcp_agent("usr_a", "Claude").await;
    (world, paul, agent)
}

fn ok(r: &Value) -> &Value {
    assert_eq!(r["isError"], false, "{r}");
    &r["structuredContent"]
}

#[tokio::test]
async fn grant_tools_need_the_grants_scope_and_never_self_grant() {
    let (world, paul, agent) = owner_paul_and_claude().await;

    let no_scope = world.tool(&agent.token, "grants_list", json!({})).await;
    assert_eq!(
        no_scope["isError"], true,
        "a token without the grants scope refuses the grant tools"
    );

    let token = world
        .mint_mcp_token(&agent.did, &["messages", "grants"])
        .await;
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
    let token = world
        .mint_mcp_token(&agent.did, &["messages", "grants"])
        .await;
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
async fn console_tools_run_the_console_routes_under_the_agents_own_role() {
    let (world, paul, agent) = owner_paul_and_claude().await;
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
        !names(&list.body)
            .iter()
            .any(|n| n.starts_with("console_") || n.starts_with("mail_")),
        "an agent with no role in its Org sees no console tools"
    );
    let refused = world
        .tool(
            &agent.token,
            "console_put_permissions_agents_id",
            json!({ "id": paul, "body": { "display_name": "Nope" } }),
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
    let listed = names(&list.body);
    assert_eq!(
        listed.iter().filter(|n| n.starts_with("console_")).count(),
        assay_auth::console::routes::ROUTES.len(),
        "one tool per console route"
    );
    assert!(listed.contains(&"console_put_permissions_agents_id".to_string()));
    mail_tools_reach_their_routes(&world, &agent, &listed).await;

    let agents = world
        .tool(&agent.token, "console_get_permissions_agents", json!({}))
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
            "console_put_permissions_agents_id",
            json!({ "id": paul, "body": { "display_name": "Paul Prime", "role": "writer", "runs_on": "lab" } }),
        )
        .await;
    assert_eq!(ok(&edited)["name"], "Paul Prime");
    assert_eq!(ok(&edited)["role"], "writer");
    assert_eq!(ok(&edited)["runs_on"], "lab");

    let set = world
        .tool(
            &agent.token,
            "console_put_permissions_messaging_policy",
            json!({ "body": { "agent_messaging_default": "deny" } }),
        )
        .await;
    assert_eq!(ok(&set)["agent_messaging_default"], "deny");
    let policy = world
        .tool(
            &agent.token,
            "console_get_permissions_messaging_policy",
            json!({}),
        )
        .await;
    assert_eq!(ok(&policy)["agent_messaging_default"], "deny");

    let invite = world
        .tool(
            &agent.token,
            "console_post_members_invites",
            json!({ "body": { "role": "member" } }),
        )
        .await;
    assert_eq!(ok(&invite)["created_by"], agent.did.as_str());
    let admin_invite = world
        .tool(
            &agent.token,
            "console_post_members_invites",
            json!({ "body": { "role": "admin" } }),
        )
        .await;
    assert_eq!(
        admin_invite["isError"], true,
        "an admin agent cannot invite an admin"
    );
    let promote = world
        .tool(
            &agent.token,
            "console_patch_members_user_id",
            json!({ "user_id": agent.did, "body": { "role": "owner" } }),
        )
        .await;
    assert_eq!(
        promote["isError"], true,
        "an agent cannot raise its own role"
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
        .tool(&agent.token, "console_get_permissions_agents", json!({}))
        .await;
    assert_eq!(demoted["isError"], true, "demotion takes effect at once");
}

async fn mail_tools_reach_their_routes(world: &World, agent: &McpAgent, listed: &[String]) {
    assert_eq!(
        listed.iter().filter(|n| n.starts_with("mail_")).count(),
        assay_mail::api::ROUTES.len() - 2,
        "one tool per messages route except the two raw blob routes"
    );
    assert!(!listed.contains(&"mail_post_blobs".to_string()));
    for tool in [
        "mail_get_storage_me",
        "mail_get_storage_usage",
        "mail_get_owner_notifications",
        "mail_get_files",
        "mail_get_owner_inbox",
    ] {
        let r = world.tool(&agent.token, tool, json!({})).await;
        assert_ne!(r["isError"], true, "{tool}: {r}");
    }
    let missing = world
        .tool(
            &agent.token,
            "mail_delete_files_id",
            json!({ "id": "file_missing" }),
        )
        .await;
    let why: Value = serde_json::from_str(missing["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        why["status"], 404,
        "the delete reached the handler: {missing}"
    );
}

/// The route's answer to a refused tool call, with its HTTP `status`.
fn refusal(r: &Value) -> Value {
    assert_eq!(r["isError"], true, "{r}");
    serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn grant_in_a(principal: &str, scope: &str, policy: &str) -> assay_auth::authz::Grant {
    assay_auth::authz::Grant::new(principal, "usr_a", scope, policy)
}

async fn put_grant(world: &World, principal: &str, scope: &str, policy: &str) {
    let console = world.auth.console.as_ref().unwrap();
    let g = grant_in_a(principal, scope, policy);
    console.put_grant(&g, "usr_a", 1.0).await.unwrap();
}

#[tokio::test]
async fn console_tools_decide_by_the_agents_grants_in_each_org() {
    let (world, paul, agent) = owner_paul_and_claude().await;
    world.add_owner("usr_b", "other").await;
    let t = agent.token.as_str();
    let status = |r: &Value| refusal(r)["status"].clone();
    put_grant(&world, &agent.did, "org/usr_a", "role:viewer").await;
    let list = world.rpc(t, Framing::Legacy, "tools/list", json!({})).await;
    let described = |tool: &str| -> String {
        let tools = list.body["result"]["tools"].as_array().unwrap();
        let found = tools.iter().find(|x| x["name"] == tool).unwrap();
        found["description"].as_str().unwrap().to_string()
    };
    assert!(described("console_post_groups").contains("Needs `groups.manage` in the Org."));
    assert!(
        described("console_get_authz_grants_policies").contains("Needs `authz.read` in the Org.")
    );
    assert!(
        described("console_patch_groups_slug").contains("or on the group named by `slug`"),
        "an object-scoped route says which parameter its grant may name"
    );

    assert!(ok(&world.tool(t, "console_get_groups", json!({})).await)["groups"].is_array());
    let elsewhere = world
        .tool(t, "console_get_groups", json!({ "org": "usr_b" }))
        .await;
    assert_eq!(
        status(&elsewhere),
        404,
        "no grant in that Org: it is hidden"
    );
    for (tool, args) in [
        ("console_post_groups", json!({ "body": { "slug": "ops" } })),
        ("console_get_authz_grants_policies", json!({})),
        ("console_get_me_clients", json!({})),
        (
            "console_post_grants_requests_id_deny",
            json!({ "id": "req_any" }),
        ),
    ] {
        let r = world.tool(t, tool, args).await;
        assert_eq!(status(&r), 403, "a viewer lacks the permission for {tool}");
    }

    put_grant(&world, &agent.did, "org/usr_a", "role:member").await;
    let policies = || world.tool(t, "console_get_authz_grants_policies", json!({}));
    assert_eq!(
        status(&policies().await),
        403,
        "a member, the highest role below admin, lacks authz.read"
    );
    put_grant(&world, &agent.did, "org/usr_a", "action:authz.read").await;
    assert!(ok(&policies().await)["roles"].is_array());

    put_grant(&world, &agent.did, "org/usr_a", "role:admin").await;
    put_grant(&world, &agent.did, "org/usr_a", "action:authz.manage").await;
    admin_manages_the_org_over_mcp(&world, &agent, &paul).await;

    let console = world.auth.console.as_ref().unwrap();
    let admin = grant_in_a(&agent.did, "org/usr_a", "role:admin");
    assert!(console.delete_grant(&admin).await.unwrap());
    put_grant(
        &world,
        &agent.did,
        "org/usr_a/group/ops",
        "action:groups.manage",
    )
    .await;
    let rename = |slug: &str| json!({ "slug": slug, "body": { "name": "Renamed" } });
    let own = world
        .tool(t, "console_patch_groups_slug", rename("ops"))
        .await;
    assert_eq!(
        ok(&own)["name"],
        "Renamed",
        "a grant on one group reaches it"
    );
    let other = world
        .tool(t, "console_patch_groups_slug", rename("eng"))
        .await;
    assert_eq!(status(&other), 403, "and no other group");
}

/// Members and roles, groups, requests and clients, as an admin agent that
/// also holds `authz.manage`.
async fn admin_manages_the_org_over_mcp(world: &World, agent: &McpAgent, paul: &str) {
    let t = agent.token.as_str();
    for slug in ["ops", "eng"] {
        let made = world
            .tool(
                t,
                "console_post_groups",
                json!({ "body": { "slug": slug } }),
            )
            .await;
        assert_eq!(ok(&made)["slug"], slug);
    }
    let policies = world
        .tool(t, "console_get_authz_grants_policies", json!({}))
        .await;
    let roles = ok(&policies)["roles"].as_array().unwrap().clone();
    let holds = |role: &str, action: &str| {
        roles.iter().any(|r| {
            r["policy"] == role && r["actions"].as_array().unwrap().iter().any(|a| a == action)
        })
    };
    assert!(holds("role:owner", "org.delete") && !holds("role:viewer", "groups.manage"));
    assert!(
        ok(&policies)["actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["policy"] == "action:groups.manage")
    );

    let grant = |policy: &str| json!({ "body": { "principal": paul, "policy": policy } });
    let granted = world
        .tool(t, "console_post_authz_grants", grant("role:member"))
        .await;
    assert_eq!(ok(&granted)["scope"], "org/usr_a");
    let past_itself = world
        .tool(t, "console_post_authz_grants", grant("role:owner"))
        .await;
    assert_eq!(
        refusal(&past_itself)["status"],
        403,
        "no grant beyond the granter's own"
    );
    let listed = world.tool(t, "console_get_authz_grants", json!({})).await;
    assert!(
        ok(&listed)["grants"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["principal"] == paul && g["policy"] == "role:member")
    );

    let clients = world.tool(t, "console_get_me_clients", json!({})).await;
    assert!(ok(&clients)["clients"].is_array());

    let bob = world.connect_mcp_agent("usr_a", "Bob").await;
    let bob_token = world
        .mint_mcp_token(&bob.did, &["messages", "grants"])
        .await;
    let asked = world
        .tool(&bob_token, "grant_request", json!({ "to": paul }))
        .await;
    let id = ok(&asked)["id"].as_str().unwrap().to_string();
    let pending = world
        .tool(t, "console_get_grants_requests", json!({}))
        .await;
    assert!(
        ok(&pending)["requests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == id.as_str())
    );
    let denied = world
        .tool(
            t,
            "console_post_grants_requests_id_deny",
            json!({ "id": id }),
        )
        .await;
    assert_eq!(ok(&denied)["status"], "denied");
}

#[test]
fn every_messages_route_names_a_known_permission() {
    use assay_auth::authz::catalogue::{OPEN, SELF, least_role};
    for (method, path, permission, _) in assay_mail::api::ROUTES {
        assert!(
            [SELF, OPEN].contains(permission) || least_role(permission).is_some(),
            "{method} {path} names unknown permission {permission}"
        );
    }
}

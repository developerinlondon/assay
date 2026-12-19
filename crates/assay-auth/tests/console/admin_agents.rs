//! An agent reaches the console with its own engine token and passes exactly
//! what its tenant role allows a human member: an Admin manages, an Owner
//! also transfers and deletes, nobody raises its own role, and account
//! routes do not apply to agents.

use super::harness::*;
use super::lab::{self, Agent, Auth, Lab, OWNER, STRANGER};
use assay_auth::console::tenancy::TENANT_HEADER;
use assay_auth::console::tenancy_store::{TENANT_PENDING_DELETION, TenantState};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt;

const BASE: &str = "/api/permissions";

async fn make_admin(l: &Lab, owner: &str, a: &Agent) {
    let r = l
        .call(
            "PUT",
            &format!("{BASE}/agents/{}/admin", a.id),
            Auth::Session(owner),
            Some(json!({ "admin": true })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{:?}", r.body);
}

/// An admin agent of `OWNER`'s Org and its engine token.
async fn admin_agent(l: &Lab) -> (Agent, String) {
    let adm = l.agent(OWNER, "admin-bot", 2).await;
    make_admin(l, OWNER, &adm).await;
    let token = l.token(&adm.did, &adm.key).await;
    (adm, token)
}

async fn edit(l: &Lab, token: &str, id: &str, body: Value) -> lab::Reply {
    l.call(
        "PUT",
        &format!("{BASE}/agents/{id}"),
        Auth::Bearer(token),
        Some(body),
    )
    .await
}

#[tokio::test]
async fn an_admin_agent_edits_another_agents_name_and_role_and_is_the_audited_actor() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let (adm, token) = admin_agent(&l).await;
    let r = edit(
        &l,
        &token,
        &ada.id,
        json!({ "display_name": "Ada Prime", "role": "researcher", "tags": ["search"] }),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["name"], "Ada Prime");
    assert_eq!(r.body["role"], "researcher");
    let listed = l
        .call("GET", &format!("{BASE}/agents"), Auth::Bearer(&token), None)
        .await;
    assert_eq!(listed.status, StatusCode::OK, "{:?}", listed.body);
    assert_eq!(
        listed.body["tenant_id"], OWNER,
        "an agent acts in its own Org"
    );
    assert_eq!(listed.body["role"], "admin");

    let events = audit(&l, Auth::Session(OWNER), "?kind=agent").await;
    let edited = events
        .iter()
        .find(|e| e["action"] == "agent.edited")
        .expect("edit audited");
    assert_eq!(
        edited["actor"],
        adm.did.as_str(),
        "the agent's DID is the actor"
    );
    assert_eq!(edited["subject"], ada.did.as_str());
}

#[tokio::test]
async fn an_agent_without_the_admin_role_is_refused() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let plain = l.agent(OWNER, "plain", 3).await;
    let token = l.token(&plain.did, &plain.key).await;
    let r = edit(&l, &token, &ada.id, json!({ "display_name": "Nope" })).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{:?}", r.body);
    let listed = l
        .call("GET", &format!("{BASE}/agents"), Auth::Bearer(&token), None)
        .await;
    assert_eq!(
        listed.status,
        StatusCode::NOT_FOUND,
        "a non-member agent reads nothing"
    );

    l.ctx
        .console
        .as_ref()
        .unwrap()
        .put_member(OWNER, &plain.did, "member", 1.0)
        .await
        .unwrap();
    let r = edit(&l, &token, &ada.id, json!({ "display_name": "Nope" })).await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "a member agent cannot manage: {:?}",
        r.body
    );
}

async fn put_role(l: &Lab, member: &str, role: &str) {
    l.ctx
        .console
        .as_ref()
        .unwrap()
        .put_member(OWNER, member, role, 1.0)
        .await
        .unwrap();
}

async fn set_role(l: &Lab, token: &str, member: &str, role: &str) -> lab::Reply {
    l.call(
        "PATCH",
        &format!("/api/members/{member}"),
        Auth::Bearer(token),
        Some(json!({ "role": role })),
    )
    .await
}

async fn set_admin(l: &Lab, token: &str, a: &Agent) -> lab::Reply {
    l.call(
        "PUT",
        &format!("{BASE}/agents/{}/admin", a.id),
        Auth::Bearer(token),
        Some(json!({ "admin": true })),
    )
    .await
}

/// Ask for and confirm a danger action as the bearer of `token`.
async fn danger(l: &Lab, token: &str, action: &str, params: Value) -> lab::Reply {
    let asked = l
        .call(
            "POST",
            &format!("/api/danger/{action}"),
            Auth::Bearer(token),
            Some(params),
        )
        .await;
    if asked.status != StatusCode::OK {
        return asked;
    }
    l.call(
        "POST",
        &format!("/api/danger/{action}/confirm"),
        Auth::Bearer(token),
        Some(json!({ "confirm_token": asked.body["confirm_token"] })),
    )
    .await
}

async fn role_of(l: &Lab, member: &str) -> Value {
    let r = l
        .call("GET", "/api/members", Auth::Session(OWNER), None)
        .await;
    r.body["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["user_id"] == member)
        .map_or(Value::Null, |m| m["role"].clone())
}

#[tokio::test]
async fn an_admin_agent_is_refused_on_owner_routes_and_account_routes_do_not_apply() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let (_adm, token) = admin_agent(&l).await;
    assert_eq!(
        set_admin(&l, &token, &ada).await.status,
        StatusCode::FORBIDDEN,
        "an admin cannot grant Admin"
    );
    let admin_invite = l
        .call(
            "POST",
            "/api/members/invites",
            Auth::Bearer(&token),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(admin_invite.status, StatusCode::FORBIDDEN);
    assert_eq!(
        set_role(&l, &token, &ada.did, "admin").await.status,
        StatusCode::FORBIDDEN
    );
    for action in ["transfer-ownership", "delete-tenant", "revoke-agents"] {
        let r = danger(&l, &token, action, json!({ "to_user_id": STRANGER })).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{action}: {:?}", r.body);
    }
    for path in ["/api/me/tokens", "/api/me/sessions"] {
        let r = l.call("GET", path, Auth::Bearer(&token), None).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}: {:?}", r.body);
        assert_eq!(r.body["error"], "not applicable to agents");
    }
    let members = l
        .call("GET", "/api/members", Auth::Bearer(&token), None)
        .await;
    assert_eq!(
        members.status,
        StatusCode::OK,
        "member routes are open to agents: {:?}",
        members.body
    );
}

#[tokio::test]
async fn an_agent_cannot_raise_its_own_role() {
    let l = console_lab().await;
    let (adm, token) = admin_agent(&l).await;
    let r = set_role(&l, &token, &adm.did, "owner").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);
    assert_eq!(role_of(&l, &adm.did).await, "admin");

    let plain = l.agent(OWNER, "plain", 3).await;
    put_role(&l, &plain.did, "member").await;
    let token = l.token(&plain.did, &plain.key).await;
    assert_eq!(
        set_admin(&l, &token, &plain).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        set_role(&l, &token, &plain.did, "admin").await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(role_of(&l, &plain.did).await, "member");
}

#[tokio::test]
async fn an_owner_agent_promotes_agents_transfers_and_runs_owner_actions() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let boss = l.agent(OWNER, "boss", 2).await;
    put_role(&l, &boss.did, "owner").await;
    let token = l.token(&boss.did, &boss.key).await;

    assert_eq!(
        set_admin(&l, &token, &ada).await.status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(role_of(&l, &ada.did).await, "admin");
    let r = set_role(&l, &token, &ada.did, "owner").await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(role_of(&l, &ada.did).await, "owner");

    put_role(&l, STRANGER, "member").await;
    let r = danger(
        &l,
        &token,
        "transfer-ownership",
        json!({ "to_user_id": STRANGER }),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(role_of(&l, STRANGER).await, "owner");
    assert_eq!(role_of(&l, &boss.did).await, "admin");
    let r = danger(&l, &token, "delete-tenant", json!({})).await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "the old owner lost the danger zone"
    );

    let ada_token = l.token(&ada.did, &ada.key).await;
    let r = danger(&l, &ada_token, "delete-tenant", json!({})).await;
    assert_eq!(
        r.body["error"], "only the founder can delete a personal tenant",
        "the founder rule binds every co-owner alike: {:?}",
        r.body
    );
    let r = danger(&l, &ada_token, "rotate-keys", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let events = audit(&l, Auth::Session(OWNER), "").await;
    let deleted = events
        .iter()
        .find(|e| e["action"] == "danger.rotate-keys")
        .expect("rotation audited");
    assert_eq!(deleted["actor"], ada.did.as_str());
}

/// A member invite from `OWNER`'s admin agent, redeemed by `STRANGER`
/// after the agent's status is set to `status`.
async fn redeem_agent_invite(status: &str) -> lab::Reply {
    let l = console_lab().await;
    let (adm, token) = admin_agent(&l).await;
    let r = l
        .call(
            "POST",
            "/api/members/invites",
            Auth::Bearer(&token),
            Some(json!({ "role": "member" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    assert_eq!(r.body["created_by"], adm.did.as_str());
    set_status(&l, &adm, status).await;
    l.call(
        "POST",
        "/api/members/accept",
        Auth::Session(STRANGER),
        Some(json!({ "code": r.body["code"] })),
    )
    .await
}

#[tokio::test]
async fn an_admin_agent_creates_a_member_invite_that_dies_with_its_revocation() {
    let live = redeem_agent_invite("active").await;
    assert_eq!(live.status, StatusCode::OK, "{:?}", live.body);
    let dead = redeem_agent_invite("revoked").await;
    assert_ne!(
        dead.status,
        StatusCode::OK,
        "a revoked agent's invite is dead: {:?}",
        dead.body
    );
}

async fn set_status(l: &Lab, a: &Agent, status: &str) {
    let r = l
        .call(
            "POST",
            &format!("/api/agent-instances/{}/status", a.id),
            Auth::Session(OWNER),
            Some(json!({ "status": status })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
}

#[tokio::test]
async fn a_revoked_admin_agent_is_refused() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let (adm, token) = admin_agent(&l).await;
    set_status(&l, &adm, "revoked").await;
    let r = edit(&l, &token, &ada.id, json!({ "display_name": "Nope" })).await;
    assert!(
        r.status == StatusCode::FORBIDDEN || r.status == StatusCode::UNAUTHORIZED,
        "{:?} {:?}",
        r.status,
        r.body
    );
}

#[tokio::test]
async fn an_admin_agent_of_another_tenant_is_refused_even_naming_the_tenant() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let eve = l.agent(STRANGER, "eve", 5).await;
    make_admin(&l, STRANGER, &eve).await;
    let token = l.token(&eve.did, &eve.key).await;
    let req = Request::builder()
        .method("PUT")
        .uri(format!("{BASE}/agents/{}", ada.id))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(TENANT_HEADER, OWNER)
        .header(header::COOKIE, format!("assay_session=sess_{OWNER}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "display_name": "Owned" }).to_string()))
        .unwrap();
    let resp = l.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the selector and the owner's cookie are ignored: {}",
        String::from_utf8_lossy(&body)
    );
    let shown = l
        .call(
            "GET",
            &format!("{BASE}/agents/{}", ada.id),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(shown.body["name"], "ada");
}

#[tokio::test]
async fn an_admin_agent_of_a_tenant_pending_deletion_is_refused() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let (_adm, token) = admin_agent(&l).await;
    l.ctx
        .console
        .as_ref()
        .unwrap()
        .put_tenant_state(&TenantState {
            tenant_id: OWNER.into(),
            status: TENANT_PENDING_DELETION.into(),
            delete_after: Some(f64::MAX),
            requested_by: OWNER.into(),
            updated_at: 1.0,
        })
        .await
        .unwrap();
    let r = edit(&l, &token, &ada.id, json!({ "display_name": "Nope" })).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);
}

#[tokio::test]
async fn agents_reach_the_org_routes_by_their_role_in_their_own_org() {
    let l = console_lab().await;
    let (adm, token) = admin_agent(&l).await;
    let code = |t: String| {
        let l = &l;
        async move {
            l.call(
                "POST",
                "/api/agent-joins/codes",
                Auth::Bearer(&t),
                Some(json!({ "max_uses": 1 })),
            )
            .await
        }
    };
    let r = code(token.clone()).await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let r = l
        .call("GET", "/api/org-links", Auth::Bearer(&token), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);

    let r = l
        .call(
            "GET",
            &format!("/api/orgs/{OWNER}"),
            Auth::Bearer(&token),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let rename = |t: String| {
        let l = &l;
        async move {
            l.call(
                "PATCH",
                &format!("/api/orgs/{OWNER}"),
                Auth::Bearer(&t),
                Some(json!({ "name": "Renamed by an agent" })),
            )
            .await
        }
    };
    assert_eq!(
        rename(token.clone()).await.status,
        StatusCode::FORBIDDEN,
        "renaming the Org needs the owner role"
    );
    put_role(&l, &adm.did, "owner").await;
    let r = rename(token.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);

    let other = l
        .call(
            "POST",
            "/api/orgs",
            Auth::Session(STRANGER),
            Some(json!({ "name": "Elsewhere" })),
        )
        .await;
    assert_eq!(other.status, StatusCode::CREATED, "{:?}", other.body);
    let other = other.body["id"].as_str().unwrap();
    let r = l
        .call(
            "GET",
            &format!("/api/orgs/{other}"),
            Auth::Bearer(&token),
            None,
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::NOT_FOUND,
        "another Org is not the agent's"
    );

    let member = l.agent(OWNER, "plain-bot", 9).await;
    let member_token = l.token(&member.did, &member.key).await;
    assert_eq!(
        code(member_token).await.status,
        StatusCode::NOT_FOUND,
        "join codes need the admin role"
    );
}

#[tokio::test]
async fn unsetting_admin_demotes_to_member_and_keeps_other_grants() {
    let l = console_lab().await;
    let (adm, _) = admin_agent(&l).await;
    let grant = json!({ "principal": adm.did, "policy": "action:mail.read" });
    let r = l
        .call(
            "POST",
            "/api/authz-grants",
            Auth::Session(OWNER),
            Some(grant),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let r = l
        .call(
            "PUT",
            &format!("{BASE}/agents/{}/admin", adm.id),
            Auth::Session(OWNER),
            Some(json!({ "admin": false })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{:?}", r.body);
    let listed = l
        .call("GET", "/api/authz-grants", Auth::Session(OWNER), None)
        .await;
    let mut held: Vec<&str> = listed.body["grants"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|g| g["principal"] == adm.did.as_str())
        .map(|g| g["policy"].as_str().unwrap())
        .collect();
    held.sort();
    assert_eq!(held, ["action:mail.read", "role:member"]);
}

#[tokio::test]
async fn elevating_an_agent_confers_no_permission_the_elevator_lacks() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let bob = l.agent(OWNER, "bob", 2).await;
    for policy in ["action:roles.elevate", "action:agents.manage"] {
        let grant = json!({ "principal": ada.did, "policy": policy });
        let r = l
            .call(
                "POST",
                "/api/authz-grants",
                Auth::Session(OWNER),
                Some(grant),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{policy}: {:?}", r.body);
    }
    let token = l.token(&ada.did, &ada.key).await;
    for a in [&bob, &ada] {
        let r = set_admin(&l, &token, a).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);
    }
}

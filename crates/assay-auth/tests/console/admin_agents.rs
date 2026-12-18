//! An agent the owner made an Admin manages its Org through the console API
//! with its own engine token, exactly as an admin session would, and never
//! passes an owner-only, account or other-tenant route.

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
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);
    let listed = l
        .call("GET", &format!("{BASE}/agents"), Auth::Bearer(&token), None)
        .await;
    assert_eq!(
        listed.status,
        StatusCode::FORBIDDEN,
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

#[tokio::test]
async fn an_admin_agent_is_refused_on_owner_only_and_account_routes() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let (adm, token) = admin_agent(&l).await;
    let promote = l
        .call(
            "PUT",
            &format!("{BASE}/agents/{}/admin", ada.id),
            Auth::Bearer(&token),
            Some(json!({ "admin": true })),
        )
        .await;
    assert_eq!(
        promote.status,
        StatusCode::FORBIDDEN,
        "an admin agent cannot grant Admin"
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
    l.ctx
        .console
        .as_ref()
        .unwrap()
        .put_member(OWNER, &adm.did, "owner", 1.0)
        .await
        .unwrap();
    let as_owner_row = l
        .call(
            "PUT",
            &format!("{BASE}/agents/{}/admin", ada.id),
            Auth::Bearer(&token),
            Some(json!({ "admin": true })),
        )
        .await;
    assert_eq!(
        as_owner_row.status,
        StatusCode::FORBIDDEN,
        "an agent never acts above Admin, even holding an owner row"
    );
    for (method, path, body) in [
        (
            "POST",
            "/api/danger/transfer-ownership",
            json!({ "to_user_id": STRANGER }),
        ),
        ("POST", "/api/danger/delete-tenant", json!({})),
        ("POST", "/api/danger/revoke-agents", json!({})),
        ("GET", "/api/me/tokens", Value::Null),
        (
            "POST",
            "/api/me/tokens",
            json!({ "name": "x", "scopes": ["grants:read"] }),
        ),
        ("GET", "/api/me/sessions", Value::Null),
        ("GET", "/api/members", Value::Null),
    ] {
        let r = l
            .call(
                method,
                path,
                Auth::Bearer(&token),
                (!body.is_null()).then_some(body),
            )
            .await;
        assert_eq!(
            r.status,
            StatusCode::FORBIDDEN,
            "{method} {path}: {:?}",
            r.body
        );
    }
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

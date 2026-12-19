//! Members and roles and notification preferences. Each test pins a rule:
//! only an invite lets someone in, only an owner changes roles, the last
//! owner stays, and nothing crosses tenants. The danger zone is in
//! `console_danger.rs`.

#![cfg(all(
    feature = "backend-sqlite",
    feature = "auth-oidc-provider",
    feature = "auth-zanzibar"
))]

#[path = "console/agents/act_for.rs"]
mod act_for;
#[path = "console/orgs/agent_joins.rs"]
mod agent_joins;
#[path = "console/orgs/authz_grants.rs"]
mod authz_grants;
#[path = "console/agents/backfill.rs"]
mod backfill;
mod common;
#[path = "console/governance.rs"]
mod governance;
#[path = "console/harness.rs"]
mod harness;
#[path = "lifecycle/lab.rs"]
mod lab;
#[path = "console/members_view.rs"]
mod members_view;
#[path = "console/signin/org_consent.rs"]
mod org_consent;
#[path = "console/orgs/org_screens.rs"]
mod org_screens;
#[path = "console/orgs/orgs.rs"]
mod orgs;
#[path = "console/tenant_kit.rs"]
mod tenant_kit;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use harness::*;
use lab::{Auth, Lab, OWNER, Reply, STRANGER, now};
use serde_json::{Value, json};
use tenant_kit::*;
use tower::ServiceExt;

#[tokio::test]
async fn only_an_invite_lets_someone_in_and_only_once() {
    let l = with_third().await;
    let r = as_in(&l, STRANGER, OWNER, "GET", "/api/members", None).await;
    assert_eq!(
        r.status,
        StatusCode::NOT_FOUND,
        "no membership without an invite"
    );
    let r = as_in(&l, STRANGER, OWNER, "GET", "/api/agent-instances", None).await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "identity routes honour membership too"
    );

    let inv = invite(&l, OWNER, "member").await;
    assert_eq!(inv.status, StatusCode::CREATED);
    let code = inv.body["code"].as_str().unwrap().to_string();
    assert!(code.starts_with("aid_inv_"));
    let listed = l
        .call("GET", "/api/members/invites", Auth::Session(OWNER), None)
        .await;
    assert!(
        !listed.body.to_string().contains(&code),
        "codes are shown once"
    );

    let accept = |who: &'static str| {
        let code = code.clone();
        let l = &l;
        async move {
            l.call(
                "POST",
                "/api/members/accept",
                Auth::Session(who),
                Some(json!({ "code": code })),
            )
            .await
            .status
        }
    };
    assert_eq!(accept(STRANGER).await, StatusCode::OK);
    assert_eq!(accept(THIRD).await, StatusCode::NOT_FOUND, "single use");
    let members = as_in(&l, STRANGER, OWNER, "GET", "/api/members", None).await;
    assert_eq!(members.body["members"].as_array().unwrap().len(), 2);
    let r = as_in(&l, STRANGER, OWNER, "GET", "/api/groups", None).await;
    assert_eq!(r.status, StatusCode::OK, "members read");
    let r = as_in(
        &l,
        STRANGER,
        OWNER,
        "POST",
        "/api/groups",
        Some(json!({ "slug": "x" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "members do not write");
    let r = as_in(&l, THIRD, OWNER, "GET", "/api/groups", None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn revoked_and_expired_invites_do_nothing() {
    let l = with_third().await;
    let inv = invite(&l, OWNER, "member").await;
    let (id, code) = (
        inv.body["id"].as_str().unwrap(),
        inv.body["code"].as_str().unwrap(),
    );
    let r = l
        .call(
            "DELETE",
            &format!("/api/members/invites/{id}"),
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::NOT_FOUND,
        "B cannot revoke A's invite"
    );
    l.call(
        "DELETE",
        &format!("/api/members/invites/{id}"),
        Auth::Session(OWNER),
        None,
    )
    .await;
    let r = l
        .call(
            "POST",
            "/api/members/accept",
            Auth::Session(STRANGER),
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    let inv = invite(&l, OWNER, "member").await;
    let code = inv.body["code"].as_str().unwrap();
    sqlx::query("UPDATE auth.tenant_invites SET expires_at = 1")
        .execute(&l.pool)
        .await
        .unwrap();
    let r = l
        .call(
            "POST",
            "/api/members/accept",
            Auth::Session(THIRD),
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn roles_gate_agents_invites_and_role_changes() {
    let l = with_third().await;
    l.agent(OWNER, "ada", 1).await;
    join_as(&l, OWNER, STRANGER, "admin").await;
    join_as(&l, OWNER, THIRD, "member").await;
    let r = as_in(&l, STRANGER, OWNER, "GET", "/api/agent-instances", None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        r.body.as_array().unwrap().len(),
        1,
        "an admin manages the tenant's agents"
    );
    let r = as_in(&l, THIRD, OWNER, "GET", "/api/agent-instances", None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "a member does not");

    let r = as_in(
        &l,
        STRANGER,
        OWNER,
        "POST",
        "/api/members/invites",
        Some(json!({ "role": "admin" })),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "only an owner invites admins"
    );
    let r = as_in(
        &l,
        STRANGER,
        OWNER,
        "PATCH",
        &format!("/api/members/{THIRD}"),
        Some(json!({ "role": "admin" })),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "only an owner changes roles"
    );
    let r = as_in(
        &l,
        THIRD,
        OWNER,
        "DELETE",
        &format!("/api/members/{STRANGER}"),
        None,
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "a member removes nobody else"
    );
    let r = as_in(
        &l,
        STRANGER,
        OWNER,
        "DELETE",
        &format!("/api/members/{OWNER}"),
        None,
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "an admin cannot remove an owner"
    );
    let r = as_in(
        &l,
        STRANGER,
        OWNER,
        "DELETE",
        &format!("/api/members/{THIRD}"),
        None,
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::NO_CONTENT,
        "an admin removes a member"
    );
    let r = as_in(&l, THIRD, OWNER, "GET", "/api/members", None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "removal is immediate");
}

#[tokio::test]
async fn the_last_owner_can_be_neither_demoted_nor_removed() {
    let l = with_third().await;
    join_as(&l, OWNER, STRANGER, "admin").await;
    let me = format!("/api/members/{OWNER}");
    let r = l
        .call(
            "PATCH",
            &me,
            Auth::Session(OWNER),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    let r = l.call("DELETE", &me, Auth::Session(OWNER), None).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    let r = l
        .call("GET", "/api/members", Auth::Session(OWNER), None)
        .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "the refused change left the owner in place"
    );

    let them = format!("/api/members/{STRANGER}");
    let r = l
        .call(
            "PATCH",
            &them,
            Auth::Session(OWNER),
            Some(json!({ "role": "owner" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = l
        .call(
            "PATCH",
            &me,
            Auth::Session(OWNER),
            Some(json!({ "role": "member" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "another owner exists now");
    let r = l
        .call("GET", "/api/agent-instances", Auth::Session(OWNER), None)
        .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "a demoted founder no longer manages agents"
    );
    let r = as_in(&l, STRANGER, OWNER, "DELETE", &them, None).await;
    assert_eq!(
        r.status,
        StatusCode::CONFLICT,
        "the new sole owner cannot leave either"
    );
}

#[tokio::test]
async fn notification_preferences_are_per_user_and_validated() {
    let l = console_lab().await;
    let r = l
        .call("GET", "/api/me/notifications", Auth::Session(OWNER), None)
        .await;
    assert_eq!(
        r.body["preferences"]["events"]["grant_request"]["email"],
        true
    );
    assert_eq!(r.body["delivery"], "email_when_configured");
    let update = json!({
        "events": { "new_sign_in": { "email": false } },
        "quiet_hours": { "start": "22:00", "end": "07:00", "timezone": "Europe/London" },
    });
    let r = l
        .call(
            "PUT",
            "/api/me/notifications",
            Auth::Session(OWNER),
            Some(update),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        r.body["preferences"]["events"]["new_sign_in"]["email"],
        false
    );
    let bad = json!({ "events": { "lunch": { "email": true } } });
    let r = l
        .call(
            "PUT",
            "/api/me/notifications",
            Auth::Session(OWNER),
            Some(bad),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = l
        .call(
            "GET",
            "/api/me/notifications",
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(
        r.body["preferences"]["events"]["new_sign_in"]["email"],
        true
    );
    assert!(r.body["preferences"]["quiet_hours"].is_null());
}

#[tokio::test]
async fn a_demoted_founder_loses_service_endpoints_and_entitlements() {
    let l = with_third().await;
    let svc = l.agent(OWNER, "svc", 4).await;
    let r = l
        .call(
            "PATCH",
            &format!("/api/agent-instances/{}", svc.id),
            Auth::Session(OWNER),
            Some(json!({ "kind": "service" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let (tenant, slug) = lab::did_parts(&svc.did);
    let endpoints = format!("/api/services/{tenant}/{slug}/endpoints");
    let entitlements = format!("/api/services/{tenant}/{slug}/entitlements");
    assert_eq!(
        l.call("GET", &endpoints, Auth::Session(OWNER), None)
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        l.call("GET", &entitlements, Auth::Session(OWNER), None)
            .await
            .status,
        StatusCode::OK
    );
    promote(&l, STRANGER).await;
    demote_founder(&l, "member").await;
    assert_eq!(
        l.call("GET", &endpoints, Auth::Session(OWNER), None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        l.call("GET", &entitlements, Auth::Session(OWNER), None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn an_invite_dies_with_its_creators_right_to_issue_it() {
    let l = with_third().await;
    let admin_code = invite(&l, OWNER, "admin").await.body["code"]
        .as_str()
        .unwrap()
        .to_string();
    let member_code = invite(&l, OWNER, "member").await.body["code"]
        .as_str()
        .unwrap()
        .to_string();
    promote(&l, STRANGER).await;
    demote_founder(&l, "admin").await;
    let accept = |code: &str| {
        let body = json!({ "code": code });
        let l = &l;
        async move {
            l.call(
                "POST",
                "/api/members/accept",
                Auth::Session(THIRD),
                Some(body),
            )
            .await
            .status
        }
    };
    let invites = as_in(&l, STRANGER, OWNER, "GET", "/api/members/invites", None).await;
    let revoked: Vec<_> = invites.body["invites"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| !i["revoked_at"].is_null())
        .map(|i| i["role"].clone())
        .collect();
    assert_eq!(
        revoked,
        vec![json!("admin")],
        "demotion revoked the invite it can no longer issue"
    );
    assert_eq!(
        accept(&admin_code).await,
        StatusCode::NOT_FOUND,
        "an admin cannot have invited an admin"
    );
    assert_eq!(
        accept(&member_code).await,
        StatusCode::OK,
        "an admin may still invite members"
    );
}

#[tokio::test]
async fn accepting_rechecks_the_creators_role() {
    let l = with_third().await;
    promote(&l, STRANGER).await;
    let code = as_in(
        &l,
        STRANGER,
        OWNER,
        "POST",
        "/api/members/invites",
        Some(json!({ "role": "owner" })),
    )
    .await
    .body["code"]
        .as_str()
        .unwrap()
        .to_string();
    for sql in [
        "UPDATE auth.tenant_members SET role = 'member' WHERE user_id = ? AND tenant_id = ?",
        "UPDATE auth.authz_grants SET policy = 'role:member'
         WHERE principal = ? AND scope = 'org/' || ? AND policy LIKE 'role:%'",
    ] {
        sqlx::query(sql)
            .bind(STRANGER)
            .bind(OWNER)
            .execute(&l.pool)
            .await
            .unwrap();
    }
    let r = l
        .call(
            "POST",
            "/api/members/accept",
            Auth::Session(THIRD),
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_role_change_that_names_a_removed_member_changes_nothing() {
    let l = with_third().await;
    let store = l.ctx.console.as_ref().unwrap();
    use assay_auth::console::RoleChange;
    let changes = [
        RoleChange {
            user_id: THIRD.into(),
            role: Some("owner".into()),
        },
        RoleChange {
            user_id: OWNER.into(),
            role: Some("admin".into()),
        },
    ];
    assert!(
        !store.change_roles(OWNER, &changes, 1.0).await.unwrap(),
        "THIRD is no member"
    );
    let founder = async || {
        store
            .get_member(OWNER, OWNER)
            .await
            .unwrap()
            .map(|m| m.role)
    };
    assert_eq!(
        founder().await.as_deref(),
        Some("owner"),
        "the founder kept its role"
    );
    let alone = [RoleChange {
        user_id: OWNER.into(),
        role: Some("admin".into()),
    }];
    assert!(
        !store.change_roles(OWNER, &alone, 1.0).await.unwrap(),
        "no owner would remain"
    );
    assert_eq!(founder().await.as_deref(), Some("owner"));
}

#[tokio::test]
async fn a_token_acts_only_in_the_tenant_it_was_made_for() {
    let l = with_third().await;
    join_as(&l, OWNER, STRANGER, "member").await;
    group(&l, Auth::Session(OWNER), "ops").await;
    let r = l
        .call(
            "POST",
            "/api/me/tokens",
            Auth::Session(STRANGER),
            Some(json!({ "name": "t", "scopes": ["grants:read"], "tenant_id": OWNER })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let bound = r.body["token"].as_str().unwrap().to_string();
    let r = l
        .call("GET", "/api/groups", Auth::Bearer(&bound), None)
        .await;
    assert_eq!(
        r.body["groups"].as_array().unwrap().len(),
        1,
        "acts in the founder's tenant"
    );
    let own = pat(&l, STRANGER, &["grants:read"]).await;
    let req = |token: &str| {
        Request::builder()
            .uri("/api/groups")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header("x-agentid-tenant", OWNER)
            .body(Body::empty())
            .unwrap()
    };
    let status = l.app.clone().oneshot(req(&own)).await.unwrap().status();
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a token for one tenant cannot be pointed at another"
    );
    let status = l.app.clone().oneshot(req(&bound)).await.unwrap().status();
    assert_eq!(status, StatusCode::OK);
    let r = l
        .call(
            "POST",
            "/api/me/tokens",
            Auth::Session(THIRD),
            Some(json!({ "name": "t", "scopes": ["grants:read"], "tenant_id": OWNER })),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "no token for a tenant you are not in"
    );
}

#[tokio::test]
async fn account_events_are_shown_only_to_the_user_who_acted() {
    let l = with_third().await;
    join_as(&l, OWNER, STRANGER, "member").await;
    pat(&l, OWNER, &["audit:read"]).await;
    l.call("DELETE", "/api/me/sessions", Auth::Session(OWNER), None)
        .await;
    let founder = audit(&l, Auth::Session(OWNER), "?kind=account").await;
    assert_eq!(founder.len(), 2, "{founder:?}");
    let r = as_in(&l, STRANGER, OWNER, "GET", "/api/audit?kind=account", None).await;
    assert_eq!(
        r.body["events"],
        json!([]),
        "a member does not see the founder's account"
    );
}

#[tokio::test]
async fn only_an_owner_promotes_to_admin_or_owner_and_the_last_owner_stays() {
    let l = with_third().await;
    join_as(&l, OWNER, STRANGER, "admin").await;
    join_as(&l, OWNER, THIRD, "member").await;
    let patch = |who: &'static str, target: &'static str, role: &'static str| {
        let l = &l;
        async move {
            as_in(
                l,
                who,
                OWNER,
                "PATCH",
                &format!("/api/members/{target}"),
                Some(json!({ "role": role })),
            )
            .await
            .status
        }
    };
    assert_eq!(
        patch(STRANGER, THIRD, "admin").await,
        StatusCode::FORBIDDEN,
        "an admin cannot make an admin"
    );
    assert_eq!(
        patch(STRANGER, THIRD, "owner").await,
        StatusCode::FORBIDDEN,
        "an admin cannot make an owner"
    );
    assert_eq!(
        patch(STRANGER, STRANGER, "owner").await,
        StatusCode::FORBIDDEN,
        "nor promote themselves"
    );
    assert_eq!(
        patch(OWNER, THIRD, "admin").await,
        StatusCode::OK,
        "an owner can"
    );
    assert_eq!(patch(OWNER, STRANGER, "owner").await, StatusCode::OK);
    assert_eq!(
        patch(STRANGER, OWNER, "member").await,
        StatusCode::OK,
        "an owner can demote another owner"
    );
    assert_eq!(
        patch(STRANGER, STRANGER, "member").await,
        StatusCode::CONFLICT,
        "the last owner cannot demote themselves"
    );
}

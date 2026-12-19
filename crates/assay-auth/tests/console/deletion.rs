//! Deletion and data rights: removing an agent, deleting an account,
//! exporting and erasing.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::harness::*;
use crate::lab::{self, Auth, Lab, OWNER, STRANGER, TestState};

async fn publish(l: &Lab, path: &str) -> (StatusCode, Value) {
    let app = Router::new()
        .nest(
            "/pub",
            assay_auth::agent_identity::publisher_router::<TestState>(),
        )
        .with_state(TestState {
            auth: l.ctx.clone(),
        });
    let resp = app
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn set_status(l: &Lab, id: &str, status: &str) -> StatusCode {
    l.call(
        "POST",
        &format!("/api/agent-instances/{id}/status"),
        Auth::Session(OWNER),
        Some(json!({ "status": status })),
    )
    .await
    .status
}

async fn remove(l: &Lab, who: &str, id: &str) -> (StatusCode, Value) {
    let r = l
        .call(
            "POST",
            &format!("/api/agent-instances/{id}/remove"),
            Auth::Session(who),
            None,
        )
        .await;
    (r.status, r.body)
}

async fn confirm_remove(l: &Lab, id: &str, token: &str) -> StatusCode {
    l.call(
        "POST",
        &format!("/api/agent-instances/{id}/remove/confirm"),
        Auth::Session(OWNER),
        Some(json!({ "confirm_token": token })),
    )
    .await
    .status
}

async fn count(l: &Lab, sql: &str, bind: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(bind)
        .fetch_one(&l.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_removed_agent_is_a_tombstone_whose_did_answers_gone() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let bob = l.agent(OWNER, "bob", 2).await;
    let (tenant, slug) = lab::did_parts(&ada.did);
    assert_eq!(
        grant(
            &l,
            Auth::Session(OWNER),
            &agent_subject(&ada.did),
            &agent_subject(&bob.did)
        )
        .await,
        StatusCode::CREATED
    );
    assert_eq!(
        grant(
            &l,
            Auth::Session(OWNER),
            &agent_subject(&bob.did),
            &agent_subject(&ada.did)
        )
        .await,
        StatusCode::CREATED
    );
    assert_eq!(
        group(&l, Auth::Session(OWNER), "crew").await,
        StatusCode::CREATED
    );
    assert_eq!(
        join(&l, Auth::Session(OWNER), "crew", &agent_subject(&ada.did)).await,
        StatusCode::CREATED
    );

    assert_eq!(
        remove(&l, OWNER, &ada.id).await.0,
        StatusCode::CONFLICT,
        "an active agent is revoked first"
    );
    assert_eq!(set_status(&l, &ada.id, "revoked").await, StatusCode::OK);
    assert_eq!(
        remove(&l, STRANGER, &ada.id).await.0,
        StatusCode::NOT_FOUND,
        "not in the stranger's tenant"
    );
    let (status, body) = remove(&l, OWNER, &ada.id).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let token = body["confirm_token"].as_str().unwrap().to_string();
    let (_, other) = {
        assert_eq!(set_status(&l, &bob.id, "revoked").await, StatusCode::OK);
        remove(&l, OWNER, &bob.id).await
    };
    assert_eq!(
        confirm_remove(&l, &ada.id, other["confirm_token"].as_str().unwrap()).await,
        StatusCode::FORBIDDEN,
        "a token for another agent does not remove this one"
    );
    assert_eq!(confirm_remove(&l, &ada.id, &token).await, StatusCode::OK);
    assert_eq!(
        confirm_remove(&l, &ada.id, &token).await,
        StatusCode::FORBIDDEN,
        "spent once"
    );

    for path in [
        format!("/pub/{tenant}/{slug}/agent-card.json"),
        format!("/pub/{tenant}/{slug}/did.json"),
    ] {
        let (status, body) = publish(&l, &path).await;
        assert_eq!(status, StatusCode::GONE, "{path}");
        assert_eq!(body["did"], ada.did.as_str());
        assert!(body["removed_at"].as_f64().is_some());
    }
    let list = l
        .call("GET", "/api/agent-instances", Auth::Session(OWNER), None)
        .await;
    assert!(
        list.body
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["did"] != ada.did.as_str()),
        "lists skip removed agents"
    );
    assert_eq!(
        set_status(&l, &ada.id, "active").await,
        StatusCode::NOT_FOUND,
        "removed is terminal"
    );
    assert_eq!(
        set_status(&l, &ada.id, "revoked").await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(remove(&l, OWNER, &ada.id).await.0, StatusCode::NOT_FOUND);
    let reenrol = l.issue_code(OWNER, &ada.id, json!({})).await;
    assert_eq!(
        reenrol.status,
        StatusCode::FORBIDDEN,
        "no re-enrol code for a removed agent"
    );

    let row: (String, String) =
        sqlx::query_as("SELECT status, display_name FROM auth.agent_instances WHERE id = ?")
            .bind(&ada.id)
            .fetch_one(&l.pool)
            .await
            .unwrap();
    assert_eq!(row, ("removed".to_string(), String::new()));
    assert_eq!(
        count(
            &l,
            "SELECT COUNT(*) FROM auth.agent_keys WHERE instance_id = ?",
            &ada.id
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &l,
            "SELECT COUNT(*) FROM auth.zanzibar_tuples WHERE ? IN (object_id, subject_id)",
            &ada.did
        )
        .await,
        0,
        "grants naming ada as object or subject, and her group membership, are gone"
    );
    let events = audit(&l, Auth::Session(OWNER), "").await;
    assert!(
        events.iter().any(|e| e["action"] == "agent.removed"),
        "audit history is kept"
    );
    let mint = l.exchange(&ada.did, &ada.key).await;
    assert_ne!(
        mint.status,
        StatusCode::OK,
        "a removed agent cannot mint a token"
    );
}

async fn fresh_sign_in(l: &Lab, user: &str, method: &str) {
    let t = lab::now() as f64;
    let sid = format!("sess_{user}");
    let _ = l.ctx.sessions.delete(&sid).await;
    sqlx::query("DELETE FROM auth.session_meta WHERE session_id = ?")
        .bind(&sid)
        .execute(&l.pool)
        .await
        .unwrap();
    l.ctx
        .sessions
        .create(&assay_auth::store::Session {
            id: sid.clone(),
            user_id: user.to_string(),
            csrf_token: format!("csrf_{user}"),
            created_at: t,
            expires_at: t + 3600.0,
            ip_hash: None,
            user_agent_hash: None,
        })
        .await
        .unwrap();
    l.ctx
        .console
        .as_ref()
        .unwrap()
        .put_session_meta(&assay_auth::console::SessionMeta {
            session_id: sid,
            user_id: user.to_string(),
            method: method.to_string(),
            device: None,
            browser: None,
            created_at: t,
        })
        .await
        .unwrap();
}

async fn delete_account(l: &Lab, user: &str, erase: bool) -> (StatusCode, Value) {
    let r = l
        .call(
            "POST",
            "/api/me/delete",
            Auth::Session(user),
            Some(json!({ "erase": erase })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let token = r.body["confirm_token"].as_str().unwrap();
    let r = l
        .call(
            "POST",
            "/api/me/delete/confirm",
            Auth::Session(user),
            Some(json!({ "confirm_token": token })),
        )
        .await;
    (r.status, r.body)
}

async fn make_due(l: &Lab, user: &str) {
    sqlx::query("UPDATE auth.account_state SET delete_after = 0 WHERE user_id = ?")
        .bind(user)
        .execute(&l.pool)
        .await
        .unwrap();
}

async fn append(l: &Lab, tenant: &str, actor: &str, subject: Option<&str>) {
    let mut r =
        assay_auth::console::routes::audit::chained_marker(tenant, "grant", "grant.create", 1.0);
    r.actor = actor.to_string();
    r.subject = subject.map(str::to_string);
    l.ctx
        .console
        .as_ref()
        .unwrap()
        .append_audit(&r, None)
        .await
        .unwrap();
}

async fn verify(l: &Lab, who: &str) -> Value {
    let r = l
        .call(
            "POST",
            "/api/audit/verify",
            Auth::Session(who),
            Some(json!({})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    r.body
}

#[tokio::test]
async fn deleting_an_account_needs_a_fresh_sign_in_and_can_be_cancelled_within_the_window() {
    let l = console_lab().await;
    let (status, _) = delete_account(&l, OWNER, false).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "no password or passkey sign-in on record"
    );
    fresh_sign_in(&l, OWNER, "invite").await;
    assert_eq!(
        delete_account(&l, OWNER, false).await.0,
        StatusCode::FORBIDDEN,
        "an invite sign-up checked no credential"
    );
    fresh_sign_in(&l, OWNER, "oidc").await;
    sqlx::query("UPDATE auth.sessions SET created_at = created_at - 600 WHERE user_id = ?")
        .bind(OWNER)
        .execute(&l.pool)
        .await
        .unwrap();
    let (status, _) = delete_account(&l, OWNER, false).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a sign-in ten minutes old is stale"
    );
    fresh_sign_in(&l, OWNER, "oidc").await;
    let (status, body) = delete_account(&l, OWNER, false).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(body["status"], "pending_deletion");
    let r = l
        .call("GET", "/api/me/sessions", Auth::Session(OWNER), None)
        .await;
    assert_eq!(
        r.status,
        StatusCode::UNAUTHORIZED,
        "every session was revoked"
    );
    fresh_sign_in(&l, OWNER, "password").await;
    for path in ["/api/me/sessions", "/api/groups", "/api/audit"] {
        let r = l.call("GET", path, Auth::Session(OWNER), None).await;
        assert_eq!(
            r.status,
            StatusCode::FORBIDDEN,
            "{path}: only cancel is reachable"
        );
    }
    let human = assay_auth::principal::human_principal(&l.ctx, OWNER)
        .await
        .unwrap();
    assert!(
        human.is_none(),
        "a pending account is no principal for user JWTs"
    );
    let r = l
        .call("POST", "/api/me/delete/cancel", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = l
        .call("GET", "/api/me/sessions", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = l
        .call("POST", "/api/me/delete/cancel", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "nothing to cancel");
}

#[tokio::test]
async fn the_last_owner_of_a_tenant_with_an_active_agent_cannot_leave() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    fresh_sign_in(&l, OWNER, "passkey").await;
    let (status, body) = delete_account(&l, OWNER, false).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body:?}");
    assert_eq!(
        body["blockers"],
        json!([{ "tenant_id": OWNER, "reasons": ["agents"] }])
    );
    assert_eq!(set_status(&l, &ada.id, "revoked").await, StatusCode::OK);
    fresh_sign_in(&l, OWNER, "passkey").await;
    assert_eq!(delete_account(&l, OWNER, false).await.0, StatusCode::OK);
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM auth.account_state")
        .fetch_one(&l.pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
}

/// `STRANGER` owns `OWNER`'s Org by grant alone, while `OWNER`'s row still
/// says owner over a member grant: rows say the opposite of the grants.
async fn owner_by_grant_alone(l: &Lab) {
    let scope = format!("org/{OWNER}");
    l.exec(
        "DELETE FROM auth.authz_grants WHERE principal = ? AND org = ?",
        &[OWNER, OWNER],
    )
    .await;
    for (user, row, grant) in [(STRANGER, "member", "owner"), (OWNER, "owner", "member")] {
        l.exec(
            "INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at)
             VALUES (?, ?, ?, 0, 0)
             ON CONFLICT (tenant_id, user_id) DO UPDATE SET role = excluded.role",
            &[OWNER, user, row],
        )
        .await;
        l.exec(
            "INSERT INTO auth.authz_grants (principal, org, scope, policy, source, granted_by, granted_at)
             VALUES (?, ?, ?, ?, 'grant', NULL, 0)",
            &[user, OWNER, &scope, &format!("role:{grant}")],
        )
        .await;
    }
}

#[tokio::test]
async fn an_owner_by_grant_alone_is_the_last_owner_and_cannot_leave() {
    let l = console_lab().await;
    l.agent(OWNER, "ada", 1).await;
    owner_by_grant_alone(&l).await;
    fresh_sign_in(&l, STRANGER, "passkey").await;
    let (status, body) = delete_account(&l, STRANGER, false).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body:?}");
    assert_eq!(
        body["blockers"],
        json!([{ "tenant_id": OWNER, "reasons": ["members", "agents"] }])
    );
}

async fn assert_purged(l: &Lab, tenant: &str) {
    assert_eq!(tenant_status(l, tenant).await.as_deref(), Some("deleted"));
    assert_eq!(active_agents(l, tenant).await, 0);
}

#[tokio::test]
async fn an_operator_purge_takes_an_org_its_account_owns_by_grant_alone() {
    use assay_auth::console::routes::deletion::account::purge_account_now;

    let l = console_lab().await;
    l.agent(OWNER, "ada", 1).await;
    owner_by_grant_alone(&l).await;
    purge_account_now(&l.ctx, STRANGER, false).await.unwrap();
    assert_purged(&l, OWNER).await;
}

#[tokio::test]
async fn the_purge_scrubs_the_account_and_erasure_keeps_every_chain_verifiable() {
    let l = console_lab().await;
    append(&l, OWNER, &format!("user:{OWNER}"), None).await;
    append(&l, STRANGER, &format!("user:{OWNER}"), Some("grp_x")).await;
    append(
        &l,
        STRANGER,
        &format!("user:{STRANGER}"),
        Some(&format!("user:{OWNER}")),
    )
    .await;
    fresh_sign_in(&l, OWNER, "password").await;
    assert_eq!(delete_account(&l, OWNER, true).await.0, StatusCode::OK);
    let theirs = audit(&l, Auth::Session(STRANGER), "").await;
    assert!(
        theirs
            .iter()
            .any(|e| e["action"] == "account.erasure_pending"),
        "the other tenant is told"
    );
    assert_eq!(
        assay_auth::console::routes::deletion::account::purge_due(&l.ctx)
            .await
            .unwrap(),
        0,
        "not due yet"
    );
    make_due(&l, OWNER).await;
    assert_eq!(
        assay_auth::console::routes::deletion::account::purge_due(&l.ctx)
            .await
            .unwrap(),
        1
    );

    let user = l
        .ctx
        .users
        .get_user_by_id(OWNER)
        .await
        .unwrap()
        .expect("the id stays a tombstone");
    assert_eq!((user.email, user.display_name), (None, None));
    let state: String =
        sqlx::query_scalar("SELECT status FROM auth.tenant_state WHERE tenant_id = ?")
            .bind(OWNER)
            .fetch_one(&l.pool)
            .await
            .unwrap();
    assert_eq!(state, "deleted", "the empty personal tenant goes with it");
    let actors: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT actor, subject FROM auth.tenant_audit WHERE tenant_id = ? ORDER BY seq",
    )
    .bind(STRANGER)
    .fetch_all(&l.pool)
    .await
    .unwrap();
    assert!(
        actors
            .iter()
            .all(|(a, s)| !a.contains(OWNER) && !s.as_deref().unwrap_or("").contains(OWNER)),
        "{actors:?}"
    );
    let pseudonym = &actors[0].0;
    assert!(pseudonym.starts_with("erased:"));
    assert_eq!(
        actors[1].1.as_deref(),
        Some(pseudonym.as_str()),
        "one pseudonym per user within a tenant"
    );
    let v = verify(&l, STRANGER).await;
    assert_eq!(
        (v["ok"].as_bool(), v["unexplained_redactions"].as_i64()),
        (Some(true), Some(0)),
        "{v:?}"
    );
    assert!(v["redacted_rows"].as_u64().unwrap() >= 2);

    append(&l, STRANGER, "user:usr_bystander", None).await;
    sqlx::query("UPDATE auth.tenant_audit SET redacted = TRUE, actor_salt = NULL WHERE tenant_id = ? AND actor = ?")
        .bind(STRANGER)
        .bind("user:usr_bystander")
        .execute(&l.pool)
        .await
        .unwrap();
    let v = verify(&l, STRANGER).await;
    assert_eq!(
        v["unexplained_redactions"], 1,
        "a redaction no erasure names: {v:?}"
    );
    assert_eq!(v["ok"], false);
}

#[tokio::test]
async fn an_owner_hold_keeps_the_rows_and_says_so() {
    let l = console_lab().await;
    append(&l, STRANGER, &format!("user:{OWNER}"), None).await;
    let hold = l
        .call(
            "PUT",
            &format!("/api/audit/erasure-holds/{OWNER}"),
            Auth::Session(STRANGER),
            None,
        )
        .await;
    assert_eq!(hold.status, StatusCode::NO_CONTENT);
    fresh_sign_in(&l, OWNER, "password").await;
    assert_eq!(delete_account(&l, OWNER, true).await.0, StatusCode::OK);
    make_due(&l, OWNER).await;
    assert_eq!(
        assay_auth::console::routes::deletion::account::purge_due(&l.ctx)
            .await
            .unwrap(),
        1
    );
    let theirs = audit(&l, Auth::Session(STRANGER), "").await;
    assert!(theirs.iter().any(|e| e["action"] == "account.erasure_held"));
    assert!(
        theirs
            .iter()
            .any(|e| e["actor"] == format!("user:{OWNER}").as_str()),
        "held rows stay"
    );
}

#[tokio::test]
async fn export_is_session_only_fresh_hourly_and_carries_no_secrets() {
    let l = console_lab().await;
    let token = pat(&l, OWNER, &["audit:read"]).await;
    append(&l, OWNER, &format!("user:{OWNER}"), None).await;
    let r = l
        .call("POST", "/api/me/export", Auth::Bearer(&token), None)
        .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "never a personal access token"
    );
    let r = l
        .call("POST", "/api/me/export", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "needs a fresh sign-in");
    fresh_sign_in(&l, OWNER, "passkey").await;
    let resp = l
        .app
        .clone()
        .oneshot(
            Request::post("/api/me/export")
                .header("cookie", format!("assay_session=sess_{OWNER}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["cache-control"], "no-store");
    assert!(
        resp.headers()["content-disposition"]
            .to_str()
            .unwrap()
            .starts_with("attachment")
    );
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["profile"]["id"], OWNER);
    assert_eq!(body["tokens"].as_array().unwrap().len(), 1);
    assert!(!body["audit"][OWNER].as_array().unwrap().is_empty());
    for secret in ["token_hash", "sess_", token.as_str(), "csrf", "public_key"] {
        assert!(!text.contains(secret), "export carries {secret}");
    }
    let again = l
        .call("POST", "/api/me/export", Auth::Session(OWNER), None)
        .await;
    assert_eq!(again.status, StatusCode::TOO_MANY_REQUESTS);
    let mine = audit(&l, Auth::Session(OWNER), "").await;
    assert!(mine.iter().any(|e| e["action"] == "account.export"));
}

#[tokio::test]
async fn an_invite_sign_up_is_no_step_up() {
    let l = console_lab().await;
    let code = "invite-step-up-0001";
    l.ctx
        .users
        .create_signup_invite(&assay_auth::store::SignupInvite {
            code_hash: data_encoding::HEXLOWER
                .encode(&<sha2::Sha256 as sha2::Digest>::digest(code.as_bytes())),
            created_at: lab::now() as f64,
            expires_at: None,
            used_by_user_id: None,
            used_at: None,
            created_by_tenant: None,
            sent_to_email: None,
            revoked_at: None,
        })
        .await
        .unwrap();
    let signup = l
        .app
        .clone()
        .oneshot(
            Request::post("/api/signup/start")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "invite_code": code,
                        "display_name": "New",
                        "email": "new@example.com",
                        "password": "correct horse battery",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(signup.status(), StatusCode::OK);
    let cookie = signup
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("assay_session="))
        .and_then(|v| v.split(';').next())
        .unwrap()
        .to_string();
    let send = |uri: &'static str, body: Value| {
        let app = l.app.clone();
        let cookie = cookie.clone();
        async move {
            let resp = app
                .oneshot(
                    Request::post(uri)
                        .header("cookie", cookie)
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };
    let (status, body) = send("/api/me/delete", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let (status, _) = send(
        "/api/me/delete/confirm",
        json!({ "confirm_token": body["confirm_token"] }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "redeeming an invite checked no password"
    );
}

async fn connection(l: &Lab, tenant: &str, client: &str) {
    sqlx::query(
        "INSERT INTO auth.mcp_connections (tenant_id, client_id, kind, instance_id, created_at, updated_at)
         VALUES (?, ?, 'agent', NULL, 1.0, 1.0)",
    )
    .bind(tenant)
    .bind(client)
    .execute(&l.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn deleting_an_account_keeps_the_mcp_connections_of_a_tenant_another_owner_keeps() {
    let l = console_lab().await;
    let code = l
        .call(
            "POST",
            "/api/members/invites",
            Auth::Session(OWNER),
            Some(json!({ "role": "owner" })),
        )
        .await
        .body["code"]
        .as_str()
        .unwrap()
        .to_string();
    let r = l
        .call(
            "POST",
            "/api/members/accept",
            Auth::Session(STRANGER),
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    connection(&l, OWNER, "co_owners_client").await;
    connection(&l, STRANGER, "strangers_client").await;
    let in_tenant = |t: &'static str| {
        count(
            &l,
            "SELECT COUNT(*) FROM auth.mcp_connections WHERE tenant_id = ?",
            t,
        )
    };

    fresh_sign_in(&l, OWNER, "password").await;
    assert_eq!(delete_account(&l, OWNER, false).await.0, StatusCode::OK);
    assert_eq!(
        in_tenant(OWNER).await,
        1,
        "the co-owner keeps the tenant and its connections"
    );

    fresh_sign_in(&l, STRANGER, "password").await;
    let (status, body) = delete_account(&l, STRANGER, false).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(
        in_tenant(STRANGER).await,
        0,
        "a last owner's own tenant goes, connections with it"
    );
}

#[tokio::test]
async fn a_co_owner_pending_deletion_still_counts_as_an_owner_of_the_tenant() {
    let l = console_lab().await;
    let code = l
        .call(
            "POST",
            "/api/members/invites",
            Auth::Session(OWNER),
            Some(json!({ "role": "owner" })),
        )
        .await
        .body["code"]
        .as_str()
        .unwrap()
        .to_string();
    let r = l
        .call(
            "POST",
            "/api/members/accept",
            Auth::Session(STRANGER),
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    connection(&l, OWNER, "co_owners_client").await;

    fresh_sign_in(&l, STRANGER, "password").await;
    assert_eq!(delete_account(&l, STRANGER, false).await.0, StatusCode::OK);
    fresh_sign_in(&l, OWNER, "password").await;
    let (status, body) = delete_account(&l, OWNER, false).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert_eq!(
        count(
            &l,
            "SELECT COUNT(*) FROM auth.mcp_connections WHERE tenant_id = ?",
            OWNER
        )
        .await,
        1,
        "an owner whose deletion is only pending still keeps the tenant"
    );
}

#[tokio::test]
async fn a_purged_founder_is_no_implicit_owner_of_their_old_tenant() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let code = l
        .call(
            "POST",
            "/api/members/invites",
            Auth::Session(OWNER),
            Some(json!({ "role": "owner" })),
        )
        .await
        .body["code"]
        .as_str()
        .unwrap()
        .to_string();
    l.call(
        "POST",
        "/api/members/accept",
        Auth::Session(STRANGER),
        Some(json!({ "code": code })),
    )
    .await;
    let r = l
        .call(
            "PATCH",
            &format!("/api/members/{OWNER}"),
            Auth::Session(OWNER),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    fresh_sign_in(&l, OWNER, "password").await;
    assert_eq!(delete_account(&l, OWNER, false).await.0, StatusCode::OK);
    make_due(&l, OWNER).await;
    assert_eq!(
        assay_auth::console::routes::deletion::account::purge_due(&l.ctx)
            .await
            .unwrap(),
        1
    );
    let store = l.ctx.console.as_ref().unwrap();
    assert_eq!(
        assay_auth::console::tenancy::owners(store.as_ref(), OWNER)
            .await
            .unwrap(),
        vec![STRANGER.to_string()]
    );
    let identities = l.ctx.agent_identity.as_ref().unwrap();
    let instance = identities
        .get_instance(OWNER, &ada.id)
        .await
        .unwrap()
        .unwrap();
    let key = identities.list_keys(&ada.id).await.unwrap().remove(0);
    let who = assay_auth::agent_lifecycle::accountable::accountable(
        Some(store.as_ref()),
        &instance,
        key.added_by.as_deref(),
    )
    .await
    .unwrap();
    assert_eq!(who.tenant_owner.as_deref(), Some(STRANGER));
}

#[tokio::test]
async fn the_purge_drops_every_tuple_naming_the_user() {
    let l = console_lab().await;
    let eve = l.agent(STRANGER, "eve", 2).await;
    let z = l.ctx.zanzibar.as_ref().unwrap();
    use assay_auth::zanzibar::{ObjectRef, SubjectRef, Tuple};
    for t in [
        Tuple::direct(
            ObjectRef::new("agentid_agent", &eve.did),
            "message_send",
            SubjectRef::direct("user", OWNER),
        ),
        Tuple::direct(
            ObjectRef::new("user", OWNER),
            "viewer",
            SubjectRef::direct("user", STRANGER),
        ),
    ] {
        z.set_grant(&t, None).await.unwrap();
    }
    fresh_sign_in(&l, OWNER, "password").await;
    assert_eq!(delete_account(&l, OWNER, false).await.0, StatusCode::OK);
    make_due(&l, OWNER).await;
    assert_eq!(
        assay_auth::console::routes::deletion::account::purge_due(&l.ctx)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        count(
            &l,
            "SELECT COUNT(*) FROM auth.zanzibar_tuples
             WHERE (subject_type = 'user' AND subject_id = ?1)
                OR (object_type = 'user' AND object_id = ?1)",
            OWNER
        )
        .await,
        0
    );
}

#[tokio::test]
async fn the_purge_tells_every_data_hook_the_accounts_did_and_retries_when_one_fails() {
    let l = console_lab().await;
    let hook = std::sync::Arc::new(RecordingHook::default());
    l.ctx.data_hooks.register(hook.clone());
    let did = l
        .ctx
        .users
        .get_user_by_id(OWNER)
        .await
        .unwrap()
        .unwrap()
        .did();
    fresh_sign_in(&l, OWNER, "password").await;
    assert_eq!(delete_account(&l, OWNER, false).await.0, StatusCode::OK);
    make_due(&l, OWNER).await;
    let purge = || assay_auth::console::routes::deletion::account::purge_due(&l.ctx);

    hook.failing
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(purge().await.unwrap(), 0);
    hook.failing
        .store(false, std::sync::atomic::Ordering::SeqCst);
    sqlx::query("UPDATE auth.account_state SET updated_at = 0 WHERE user_id = ?")
        .bind(OWNER)
        .execute(&l.pool)
        .await
        .unwrap();
    assert_eq!(purge().await.unwrap(), 1, "a stale purge is claimed again");
    assert_eq!(hook.calls(), vec![format!("account {OWNER} {did}")]);
}

struct FailsFirstAccount {
    failed: std::sync::atomic::AtomicBool,
    purged: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl assay_auth::ctx::DataHook for FailsFirstAccount {
    async fn agent_removed(&self, _tenant_id: &str, _did: &str) -> anyhow::Result<()> {
        Ok(())
    }

    async fn account_purged(&self, user_id: &str, _did: &str) -> anyhow::Result<()> {
        if !self.failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("hook down");
        }
        self.purged.lock().unwrap().push(user_id.to_string());
        Ok(())
    }
}

#[tokio::test]
async fn one_account_whose_hook_fails_does_not_stop_the_next_from_being_purged() {
    let l = console_lab().await;
    let hook = std::sync::Arc::new(FailsFirstAccount {
        failed: Default::default(),
        purged: Default::default(),
    });
    l.ctx.data_hooks.register(hook.clone());
    for user in [OWNER, STRANGER] {
        fresh_sign_in(&l, user, "password").await;
        assert_eq!(delete_account(&l, user, false).await.0, StatusCode::OK);
        make_due(&l, user).await;
    }

    let purged = assay_auth::console::routes::deletion::account::purge_due(&l.ctx)
        .await
        .unwrap();
    assert_eq!(purged, 1, "the account after the failing one is purged");
    assert_eq!(hook.purged.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_removal_whose_data_cleanup_fails_is_recorded_and_cleaned_up_later() {
    let l = console_lab().await;
    let hook = std::sync::Arc::new(RecordingHook::default());
    l.ctx.data_hooks.register(hook.clone());
    let ada = l.agent(OWNER, "ada", 1).await;
    assert_eq!(set_status(&l, &ada.id, "revoked").await, StatusCode::OK);
    let (_, body) = remove(&l, OWNER, &ada.id).await;
    let token = body["confirm_token"].as_str().unwrap();
    let cleanup = || assay_auth::console::routes::deletion::agent::retry_cleanup(&l.ctx);

    hook.failing
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(confirm_remove(&l, &ada.id, token).await, StatusCode::OK);
    assert_eq!(
        count(
            &l,
            "SELECT COUNT(*) FROM auth.tenant_audit WHERE action = 'agent.removed' AND agent_did = ?",
            &ada.did
        )
        .await,
        1,
        "the removal is audited once although its cleanup failed"
    );
    assert!(cleanup().await.is_err());
    assert!(hook.calls().is_empty());

    hook.failing
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(cleanup().await.unwrap(), 1);
    assert_eq!(hook.calls(), vec![format!("agent {OWNER} {}", ada.did)]);
    assert_eq!(cleanup().await.unwrap(), 0, "done once, not again");
}

struct FailsForDid(std::sync::Mutex<Vec<String>>);

#[async_trait::async_trait]
impl assay_auth::ctx::DataHook for FailsForDid {
    async fn agent_removed(&self, _tenant_id: &str, did: &str) -> anyhow::Result<()> {
        if self.0.lock().unwrap().iter().any(|d| d == did) {
            anyhow::bail!("hook down");
        }
        Ok(())
    }

    async fn account_purged(&self, _user_id: &str, _did: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_permanently_failing_removal_does_not_starve_a_newer_one() {
    let l = console_lab().await;
    let hook = std::sync::Arc::new(FailsForDid(Default::default()));
    l.ctx.data_hooks.register(hook.clone());
    let mut dids = Vec::new();
    for name in ["old", "new"] {
        let agent = l.agent(OWNER, name, 1).await;
        hook.0.lock().unwrap().push(agent.did.clone());
        assert_eq!(set_status(&l, &agent.id, "revoked").await, StatusCode::OK);
        let (_, body) = remove(&l, OWNER, &agent.id).await;
        let token = body["confirm_token"].as_str().unwrap();
        assert_eq!(confirm_remove(&l, &agent.id, token).await, StatusCode::OK);
        dids.push(agent.did.clone());
    }
    hook.0.lock().unwrap().remove(1);
    sqlx::query("UPDATE auth.agent_instances SET removed_at = removed_at - 100 WHERE did = ?")
        .bind(&dids[0])
        .execute(&l.pool)
        .await
        .unwrap();
    const PURGED: &str = "SELECT COUNT(*) FROM auth.agent_identity_events WHERE did = ? AND event = 'agent.data_purged'";
    let one_at_a_time =
        || assay_auth::console::routes::deletion::agent::retry_cleanup_limited(&l.ctx, 1);

    assert!(one_at_a_time().await.is_err());
    assert_eq!(
        one_at_a_time().await.unwrap(),
        1,
        "the newer removal is tried"
    );
    assert_eq!(count(&l, PURGED, &dids[1]).await, 1);
    assert_eq!(count(&l, PURGED, &dids[0]).await, 0);
}

#[tokio::test]
async fn deleting_an_account_voids_the_re_enrol_codes_it_issued() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let code = l
        .issue_code(OWNER, &ada.id, json!({ "keep_existing_keys": false }))
        .await
        .body["code"]
        .as_str()
        .unwrap()
        .to_string();
    sqlx::query("UPDATE auth.agent_reenrol_codes SET issued_by = ?")
        .bind(STRANGER)
        .execute(&l.pool)
        .await
        .unwrap();
    fresh_sign_in(&l, STRANGER, "password").await;
    assert_eq!(delete_account(&l, STRANGER, false).await.0, StatusCode::OK);
    let key = ed25519_dalek::SigningKey::from_bytes(&[41; 32]);
    let r = l.reenrol(&ada.did, &code, &key).await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "a code outlives no account deletion of its issuer: {:?}",
        r.body
    );
}

#[tokio::test]
async fn an_account_pending_deletion_manages_no_agent_identities() {
    let l = console_lab().await;
    let bp = l
        .call(
            "POST",
            "/api/agent-blueprints",
            Auth::Session(STRANGER),
            Some(json!({ "display_name": "eve", "harness": "claude-code", "transport": "mcp" })),
        )
        .await;
    assert_eq!(bp.status, StatusCode::CREATED, "{:?}", bp.body);
    fresh_sign_in(&l, STRANGER, "password").await;
    assert_eq!(delete_account(&l, STRANGER, false).await.0, StatusCode::OK);
    fresh_sign_in(&l, STRANGER, "password").await;
    let key = ed25519_dalek::SigningKey::from_bytes(&[42; 32]);
    let stamp = l
        .call(
            "POST",
            &format!(
                "/api/agent-blueprints/{}/instances",
                bp.body["id"].as_str().unwrap()
            ),
            Auth::Session(STRANGER),
            Some(json!({ "display_name": "eve", "public_key": lab::public(&key) })),
        )
        .await;
    assert_eq!(stamp.status, StatusCode::FORBIDDEN, "{:?}", stamp.body);
    let list = l
        .call("GET", "/api/agent-instances", Auth::Session(STRANGER), None)
        .await;
    assert_eq!(
        list.status,
        StatusCode::FORBIDDEN,
        "only cancel is reachable"
    );
}

#[tokio::test]
async fn an_operator_purge_wipes_a_populated_org_now_and_frees_the_email() {
    use assay_auth::console::routes::deletion::account::purge_account_now;

    let l = console_lab_configured(
        |s| s,
        |ctx| ctx.with_signup(None, "https://agentid.example/signup".to_string(), vec![]),
    )
    .await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let bob = l.agent(OWNER, "bob", 2).await;
    assert_eq!(
        grant(
            &l,
            Auth::Session(OWNER),
            &agent_subject(&ada.did),
            &agent_subject(&bob.did)
        )
        .await,
        StatusCode::CREATED
    );
    let email = format!("{OWNER}@example.com");
    let invite = l
        .call(
            "POST",
            "/api/signup-invites",
            Auth::Session(STRANGER),
            Some(json!({})),
        )
        .await;
    assert_eq!(invite.status, StatusCode::CREATED, "{:?}", invite.body);
    let code = invite.body["code"].as_str().unwrap().to_string();
    let signup = |code: String, email: String| {
        l.call(
            "POST",
            "/api/signup/start",
            Auth::None,
            Some(json!({ "invite_code": code, "display_name": "Fresh", "email": email })),
        )
    };
    assert_eq!(
        signup(code.clone(), email.clone()).await.status,
        StatusCode::BAD_REQUEST,
        "the email is taken while the account lives"
    );

    let tuple_sql =
        "SELECT COUNT(*) FROM auth.zanzibar_tuples WHERE subject_id LIKE ?1 OR object_id LIKE ?1";
    let live = format!("%{}%", ada.did);
    assert!(count(&l, tuple_sql, &live).await > 0, "the grant exists");

    purge_account_now(&l.ctx, OWNER, false).await.unwrap();

    let tenant_state: String =
        sqlx::query_scalar("SELECT status FROM auth.tenant_state WHERE tenant_id = ?")
            .bind(OWNER)
            .fetch_one(&l.pool)
            .await
            .unwrap();
    assert_eq!(tenant_state, "deleted");
    let active: i64 = count(
        &l,
        "SELECT COUNT(*) FROM auth.agent_instances WHERE tenant_id = ? AND status = 'active'",
        OWNER,
    )
    .await;
    assert_eq!(active, 0, "every agent is revoked");
    assert_eq!(count(&l, tuple_sql, &live).await, 0, "the grant is gone");
    let old = l.ctx.users.get_user_by_id(OWNER).await.unwrap().unwrap();
    assert_eq!(old.email, None);
    assert!(
        l.ctx
            .users
            .get_user_by_email(&email)
            .await
            .unwrap()
            .is_none()
    );
    let sessions: i64 = count(
        &l,
        "SELECT COUNT(*) FROM auth.sessions WHERE user_id = ?",
        OWNER,
    )
    .await;
    assert_eq!(sessions, 0);

    let fresh = signup(code, email.clone()).await;
    assert_eq!(fresh.status, StatusCode::OK, "{:?}", fresh.body);
    let new_user = l
        .ctx
        .users
        .get_user_by_email(&email)
        .await
        .unwrap()
        .expect("the email signs up again");
    assert_ne!(new_user.id, OWNER, "a brand-new user id");
}

async fn active_agents(l: &Lab, tenant: &str) -> i64 {
    count(
        l,
        "SELECT COUNT(*) FROM auth.agent_instances WHERE tenant_id = ? AND status = 'active'",
        tenant,
    )
    .await
}

async fn tenant_status(l: &Lab, tenant: &str) -> Option<String> {
    sqlx::query_scalar("SELECT status FROM auth.tenant_state WHERE tenant_id = ?")
        .bind(tenant)
        .fetch_optional(&l.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_operator_purge_leaves_a_tenant_another_owner_shares() {
    use assay_auth::console::routes::deletion::account::purge_account_now;

    let l = console_lab().await;
    l.agent(OWNER, "mine", 1).await;
    l.agent(STRANGER, "theirs", 2).await;
    let store = l.ctx.console.clone().unwrap();
    store
        .put_member(STRANGER, OWNER, "owner", 1.0)
        .await
        .unwrap();

    purge_account_now(&l.ctx, OWNER, false).await.unwrap();

    assert_eq!(
        active_agents(&l, STRANGER).await,
        1,
        "the co-owner keeps their agent"
    );
    assert_ne!(
        tenant_status(&l, STRANGER).await.as_deref(),
        Some("deleted")
    );
    assert!(store.get_member(STRANGER, OWNER).await.unwrap().is_none());
    assert_purged(&l, OWNER).await;
}

#[tokio::test]
async fn an_operator_purge_leaves_a_personal_tenant_the_user_transferred() {
    use assay_auth::console::routes::deletion::account::{purge_account_now, purge_scope};

    let l = console_lab().await;
    l.agent(OWNER, "moved", 1).await;
    let store = l.ctx.console.clone().unwrap();
    store
        .put_member(OWNER, STRANGER, "owner", 1.0)
        .await
        .unwrap();
    store.put_member(OWNER, OWNER, "admin", 1.0).await.unwrap();
    assert!(purge_scope(&l.ctx, OWNER).await.unwrap().tenants.is_empty());

    purge_account_now(&l.ctx, OWNER, false).await.unwrap();

    assert_eq!(
        active_agents(&l, OWNER).await,
        1,
        "the new owner keeps the agents"
    );
    assert_ne!(tenant_status(&l, OWNER).await.as_deref(), Some("deleted"));
}

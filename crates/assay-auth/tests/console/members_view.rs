//! Viewer role, email-bound invites, member activity and danger impact.

use super::*;
use assay_auth::console::SessionMeta;

async fn accept(l: &Lab, user: &str, code: &str) -> Reply {
    l.call(
        "POST",
        "/api/members/accept",
        Auth::Session(user),
        Some(json!({ "code": code })),
    )
    .await
}

async fn invite_for(l: &Lab, role: &str, email: &str) -> String {
    let r = l
        .call(
            "POST",
            "/api/members/invites",
            Auth::Session(OWNER),
            Some(json!({ "role": role, "email": email })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    r.body["code"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn an_email_bound_invite_admits_only_that_verified_address() {
    let l = with_third().await;
    let code = invite_for(&l, "member", &format!("{THIRD}@EXAMPLE.com")).await;
    assert_eq!(
        accept(&l, STRANGER, &code).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        accept(&l, THIRD, &code).await.status,
        StatusCode::OK,
        "case-insensitive, unused by the refusal"
    );
    let bad = l
        .call(
            "POST",
            "/api/members/invites",
            Auth::Session(OWNER),
            Some(json!({ "role": "member", "email": "not-an-address" })),
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_viewer_reads_but_cannot_change_anything() {
    let l = with_third().await;
    join_as(&l, OWNER, THIRD, "viewer").await;
    let audit = as_in(&l, THIRD, OWNER, "GET", "/api/audit", None).await;
    assert_eq!(audit.status, StatusCode::OK, "{:?}", audit.body);
    let group = as_in(
        &l,
        THIRD,
        OWNER,
        "POST",
        "/api/groups",
        Some(json!({ "slug": "ops" })),
    )
    .await;
    assert_eq!(group.status, StatusCode::FORBIDDEN);
    let members = as_in(&l, THIRD, OWNER, "GET", "/api/members", None).await;
    assert_eq!(
        members.status,
        StatusCode::FORBIDDEN,
        "member list needs member"
    );
    let invite = as_in(
        &l,
        THIRD,
        OWNER,
        "POST",
        "/api/members/invites",
        Some(json!({ "role": "viewer" })),
    )
    .await;
    assert_eq!(invite.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn members_show_their_newest_sign_in_and_sessions_their_device() {
    let l = with_third().await;
    join_as(&l, OWNER, THIRD, "member").await;
    let store = l.ctx.console.as_ref().unwrap();
    for (at, method) in [(10.0, "password"), (20.0, "passkey")] {
        store
            .put_session_meta(&SessionMeta {
                session_id: format!("sess_{THIRD}_{at}"),
                user_id: THIRD.into(),
                method: method.into(),
                device: Some("macOS".into()),
                browser: Some("Safari".into()),
                created_at: at,
            })
            .await
            .unwrap();
    }
    store
        .put_session_meta(&SessionMeta {
            session_id: format!("sess_{THIRD}"),
            user_id: THIRD.into(),
            method: "oidc".into(),
            device: Some("iPhone".into()),
            browser: Some("Safari".into()),
            created_at: 5.0,
        })
        .await
        .unwrap();
    let r = l
        .call("GET", "/api/members", Auth::Session(OWNER), None)
        .await;
    let third = r.body["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["user_id"] == THIRD)
        .unwrap()
        .clone();
    assert_eq!(third["sign_in_method"], "passkey");
    assert_eq!(third["last_active_at"], json!(20.0));
    let as_member = as_in(&l, THIRD, OWNER, "GET", "/api/members", None).await;
    assert_eq!(as_member.status, StatusCode::OK, "{:?}", as_member.body);
    for m in as_member.body["members"].as_array().unwrap() {
        assert!(
            m.get("sign_in_method").is_none() && m.get("last_active_at").is_none(),
            "a member sees no one's sign-in activity: {m:?}"
        );
    }
    let sessions = l
        .call("GET", "/api/me/sessions", Auth::Session(THIRD), None)
        .await;
    let mine = &sessions.body["sessions"][0];
    assert_eq!(mine["device"], "iPhone", "{:?}", sessions.body);
    assert_eq!(mine["method"], "oidc");
}

#[tokio::test]
async fn the_danger_zone_counts_what_an_action_would_touch() {
    let l = with_third().await;
    l.agent(OWNER, "ada", 1).await;
    l.agent(OWNER, "bob", 2).await;
    join_as(&l, OWNER, THIRD, "member").await;
    let r = l
        .call("GET", "/api/danger", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["impact"]["active_agents"], 2);
    assert_eq!(r.body["impact"]["active_keys"], 2);
    assert!(r.body["impact"]["members"].as_u64().unwrap() >= 1);
}

#[derive(Default)]
struct Outbox(std::sync::Mutex<Vec<(String, String)>>);

#[async_trait::async_trait]
impl assay_auth::console::notify::Notifier for Outbox {
    async fn send(&self, to: &str, subject: &str, _body: &str) -> anyhow::Result<()> {
        self.0
            .lock()
            .unwrap()
            .push((to.to_string(), subject.to_string()));
        Ok(())
    }
}

async fn drained(outbox: &Outbox, n: usize) -> Vec<(String, String)> {
    for _ in 0..100 {
        if outbox.0.lock().unwrap().len() >= n {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    outbox.0.lock().unwrap().clone()
}

#[tokio::test]
async fn notifications_email_members_who_opted_in_and_skip_viewers() {
    let l = with_third().await;
    join_as(&l, OWNER, THIRD, "viewer").await;
    let outbox = std::sync::Arc::new(Outbox::default());
    let mut ctx = l.ctx.clone();
    ctx.notifier = Some(outbox.clone());
    assay_auth::console::notify::tenant_event(&ctx, OWNER, "grant_request", "s", "b").await;
    let sent = drained(&outbox, 1).await;
    assert_eq!(
        sent,
        vec![(format!("{OWNER}@example.com"), "s".to_string())]
    );

    let off = l
        .call(
            "PUT",
            "/api/me/notifications",
            Auth::Session(OWNER),
            Some(json!({ "events": { "grant_request": { "email": false } } })),
        )
        .await;
    assert_eq!(off.status, StatusCode::OK, "{:?}", off.body);
    assay_auth::console::notify::tenant_event(&ctx, OWNER, "grant_request", "s2", "b").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(outbox.0.lock().unwrap().len(), 1, "opted out");
}

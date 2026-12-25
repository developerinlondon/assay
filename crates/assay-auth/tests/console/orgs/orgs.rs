//! Orgs: a user creates any number of them and owns each, nobody outside
//! one can see or act in it, the last owner stays, and the V28 migration
//! gives every existing user an explicit founder Org.

use super::lab::{self, Auth, Lab, OWNER, Reply, STRANGER};
use super::{THIRD, as_in, with_third, with_third_on};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::Row;

pub(super) async fn create(l: &Lab, user: &str, name: &str) -> String {
    let r = l
        .call(
            "POST",
            "/api/orgs",
            Auth::Session(user),
            Some(json!({ "name": name })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    r.body["id"].as_str().unwrap().to_string()
}

pub(super) async fn join_org(l: &Lab, owner: &str, org: &str, user: &str, role: &str) {
    let r = accept_invite(l, owner, org, user, role).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
}

/// `owner` invites to `org` with `role` and `user` accepts; the accept's reply.
pub(super) async fn accept_invite(
    l: &Lab,
    owner: &str,
    org: &str,
    user: &str,
    role: &str,
) -> Reply {
    let r = as_in(
        l,
        owner,
        org,
        "POST",
        "/api/members/invites",
        Some(json!({ "role": role })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let code = r.body["code"].as_str().unwrap();
    l.call(
        "POST",
        "/api/members/accept",
        Auth::Session(user),
        Some(json!({ "code": code })),
    )
    .await
}

async fn orgs(l: &Lab, user: &str, current: Option<&str>) -> Vec<Value> {
    let r = match current {
        Some(t) => as_in(l, user, t, "GET", "/api/orgs", None).await,
        None => l.call("GET", "/api/orgs", Auth::Session(user), None).await,
    };
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    r.body["orgs"].as_array().unwrap().clone()
}

async fn blueprint(l: &Lab, user: &str, org: &str) -> Reply {
    let body = json!({
        "display_name": "Ops", "harness": "claude-code", "transport": "mcp", "grants": [],
    });
    as_in(l, user, org, "POST", "/api/agent-blueprints", Some(body)).await
}

fn find<'a>(list: &'a [Value], id: &str) -> &'a Value {
    list.iter().find(|o| o["id"] == id).expect("org listed")
}

#[tokio::test]
async fn organisation_only_accounts_can_create_but_never_select_a_personal_workspace() {
    let l = crate::harness::console_lab_configured(
        |store| store,
        |ctx| ctx.with_organisation_only(true),
    )
    .await;
    assert!(orgs(&l, OWNER, None).await.is_empty());
    let account = l
        .call("GET", "/api/whoami", Auth::Session(OWNER), None)
        .await;
    assert_eq!(account.status, StatusCode::OK);
    assert_eq!(account.body["user_id"], OWNER);
    assert!(account.body["org_id"].is_null());
    assert!(account.body["org_name"].is_null());
    let id = create(&l, OWNER, "Acme").await;
    let list = orgs(&l, OWNER, Some(OWNER)).await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], id);
    assert_eq!(list[0]["is_current"], false);
    assert_eq!(
        blueprint(&l, OWNER, OWNER).await.status,
        StatusCode::FORBIDDEN
    );
    let members = as_in(&l, OWNER, OWNER, "GET", "/api/members", None).await;
    assert_eq!(members.status, StatusCode::FORBIDDEN);
    assert_eq!(blueprint(&l, OWNER, &id).await.status, StatusCode::CREATED);
    assert_eq!(orgs(&l, OWNER, Some(&id)).await[0]["is_current"], true);
    join_org(&l, OWNER, &id, STRANGER, "member").await;
    assert_eq!(orgs(&l, STRANGER, None).await[0]["id"], id);
}

async fn creator_owns_each_of_several_orgs(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let r = l
        .call(
            "POST",
            "/api/orgs",
            Auth::Session(OWNER),
            Some(json!({ "name": "Acme" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let a = r.body["id"].as_str().unwrap().to_string();
    assert!(a.starts_with("org_"), "{a}");
    assert_eq!(r.body["role"], "owner");
    assert_eq!(r.body["did"], format!("did:web:identity.example.test:{a}"));
    assert_eq!(r.body["member_count"], 1);
    let caps = r.body["capabilities"].as_array().unwrap();
    for cap in ["org.rename", "org.delete", "agent.add", "human.invite"] {
        assert!(caps.iter().any(|c| c == cap), "{cap} missing: {caps:?}");
    }
    let b = create(&l, OWNER, "Beta").await;
    assert_ne!(a, b);

    let list = orgs(&l, OWNER, Some(&b)).await;
    assert_eq!(list.len(), 3, "personal plus two: {list:?}");
    assert_eq!(find(&list, OWNER)["role"], "owner");
    assert_eq!(find(&list, &a)["name"], "Acme");
    assert_eq!(find(&list, &a)["is_current"], false);
    assert_eq!(find(&list, &b)["is_current"], true);
    assert_eq!(
        orgs(&l, STRANGER, None).await.len(),
        1,
        "nobody else sees them"
    );

    for bad in [json!({ "name": "  " }), json!({ "name": "x".repeat(101) })] {
        let r = l
            .call("POST", "/api/orgs", Auth::Session(OWNER), Some(bad))
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
    }
    let r = l
        .call(
            "POST",
            "/api/orgs",
            Auth::None,
            Some(json!({ "name": "x" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    l.finish().await;
}

async fn an_org_id_is_never_its_own_owner(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let org = create(&l, OWNER, "Acme").await;
    join_org(&l, OWNER, &org, THIRD, "admin").await;
    let r = as_in(
        &l,
        THIRD,
        &org,
        "PATCH",
        &format!("/api/members/{org}"),
        Some(json!({ "title": "x" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{:?}", r.body);
    assert_eq!(
        l.texts(
            "SELECT user_id FROM auth.tenant_members WHERE tenant_id = ? AND user_id = ?",
            &[&org, &org],
        )
        .await,
        Vec::<String>::new(),
        "no phantom owner row"
    );
    let r = l
        .call(
            "POST",
            &format!("/api/orgs/{org}/leave"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "the last owner stays");
    let console = l.ctx.console.as_deref().unwrap();
    assert_eq!(
        assay_auth::console::tenancy::owners(console, &org)
            .await
            .unwrap(),
        [OWNER],
        "an Org's owners are its human owners only"
    );
    l.finish().await;
}

#[tokio::test]
async fn an_org_id_is_never_its_own_owner_sqlite() {
    an_org_id_is_never_its_own_owner(false).await;
}

#[tokio::test]
async fn an_org_id_is_never_its_own_owner_pg() {
    an_org_id_is_never_its_own_owner(true).await;
}

#[tokio::test]
async fn creator_owns_each_of_several_orgs_sqlite() {
    creator_owns_each_of_several_orgs(false).await;
}

#[tokio::test]
async fn creator_owns_each_of_several_orgs_pg() {
    creator_owns_each_of_several_orgs(true).await;
}

async fn a_stranger_cannot_see_or_act_in_an_org(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let org = create(&l, OWNER, "Acme").await;
    let path = format!("/api/orgs/{org}");
    for (method, uri, body) in [
        ("GET", path.clone(), None),
        ("PATCH", path.clone(), Some(json!({ "name": "Mine" }))),
        ("DELETE", path.clone(), Some(json!({}))),
        ("POST", format!("{path}/leave"), None),
    ] {
        let r = l.call(method, &uri, Auth::Session(STRANGER), body).await;
        assert_eq!(
            r.status,
            StatusCode::NOT_FOUND,
            "{method} {uri}: {:?}",
            r.body
        );
    }
    let r = as_in(&l, STRANGER, &org, "GET", "/api/members", None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = as_in(
        &l,
        STRANGER,
        &org,
        "POST",
        "/api/members/invites",
        Some(json!({ "role": "member" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = blueprint(&l, STRANGER, &org).await;
    assert!(
        r.status == StatusCode::FORBIDDEN || r.status == StatusCode::NOT_FOUND,
        "{:?} {:?}",
        r.status,
        r.body
    );

    join_org(&l, OWNER, &org, THIRD, "member").await;
    let r = as_in(&l, THIRD, &org, "GET", "/api/members", None).await;
    assert_eq!(r.status, StatusCode::OK, "a member reads the roster");
    let r = as_in(&l, THIRD, OWNER, "GET", "/api/members", None).await;
    assert_eq!(
        r.status,
        StatusCode::NOT_FOUND,
        "but not the creator's own tenant"
    );
    assert_eq!(orgs(&l, THIRD, None).await.len(), 2);
    l.finish().await;
}

#[tokio::test]
async fn a_stranger_cannot_see_or_act_in_an_org_sqlite() {
    a_stranger_cannot_see_or_act_in_an_org(false).await;
}

#[tokio::test]
async fn a_stranger_cannot_see_or_act_in_an_org_pg() {
    a_stranger_cannot_see_or_act_in_an_org(true).await;
}

async fn the_last_owner_stays(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    let org = create(&l, OWNER, "Acme").await;
    let leave = format!("/api/orgs/{org}/leave");
    let me = format!("/api/members/{OWNER}");

    let r = l.call("POST", &leave, Auth::Session(OWNER), None).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "leave: {:?}", r.body);
    let r = as_in(
        &l,
        OWNER,
        &org,
        "PATCH",
        &me,
        Some(json!({ "role": "admin" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "demote: {:?}", r.body);
    let r = as_in(&l, OWNER, &org, "DELETE", &me, None).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "remove: {:?}", r.body);

    join_org(&l, OWNER, &org, THIRD, "member").await;
    let r = l.call("POST", &leave, Auth::Session(THIRD), None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "a member may leave");
    let r = l
        .call(
            "GET",
            &format!("/api/orgs/{org}"),
            Auth::Session(THIRD),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "and is gone");

    join_org(&l, OWNER, &org, STRANGER, "member").await;
    let other = format!("/api/members/{STRANGER}");
    let r = as_in(
        &l,
        OWNER,
        &org,
        "PATCH",
        &other,
        Some(json!({ "role": "owner" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let r = l.call("POST", &leave, Auth::Session(OWNER), None).await;
    assert_eq!(
        r.status,
        StatusCode::NO_CONTENT,
        "a second owner frees the first"
    );
    let r = l.call("POST", &leave, Auth::Session(STRANGER), None).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "and is then the last");
    l.finish().await;
}

#[tokio::test]
async fn the_last_owner_stays_sqlite() {
    the_last_owner_stays(false).await;
}

#[tokio::test]
async fn the_last_owner_stays_pg() {
    the_last_owner_stays(true).await;
}

#[tokio::test]
async fn only_an_owner_renames_or_deletes() {
    let l = with_third().await;
    let org = create(&l, OWNER, "Acme").await;
    join_org(&l, OWNER, &org, THIRD, "admin").await;
    let path = format!("/api/orgs/{org}");

    let r = l.call("GET", &path, Auth::Session(THIRD), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["role"], "admin");
    let caps = r.body["capabilities"].as_array().unwrap();
    assert!(caps.iter().any(|c| c == "agent.add"));
    assert!(!caps.iter().any(|c| c == "org.rename" || c == "org.delete"));

    let r = l
        .call(
            "PATCH",
            &path,
            Auth::Session(THIRD),
            Some(json!({ "name": "Taken" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = l
        .call("DELETE", &path, Auth::Session(THIRD), Some(json!({})))
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);

    let r = l
        .call(
            "PATCH",
            &path,
            Auth::Session(OWNER),
            Some(json!({ "name": "Acme Ltd" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["name"], "Acme Ltd");
    assert_eq!(
        l.call("GET", &path, Auth::Session(THIRD), None).await.body["name"],
        "Acme Ltd"
    );

    let r = l
        .call("DELETE", &path, Auth::Session(OWNER), Some(json!({})))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let token = r.body["confirm_token"].as_str().unwrap().to_string();
    let r = as_in(
        &l,
        OWNER,
        &org,
        "POST",
        "/api/danger/delete-tenant/confirm",
        Some(json!({ "confirm_token": token })),
    )
    .await;
    assert!(r.status.is_success(), "{:?} {:?}", r.status, r.body);
}

#[tokio::test]
async fn titles_are_set_and_listed() {
    let l = with_third().await;
    let org = create(&l, OWNER, "Acme").await;
    join_org(&l, OWNER, &org, THIRD, "member").await;
    join_org(&l, OWNER, &org, STRANGER, "member").await;
    let third = format!("/api/members/{THIRD}");

    let r = as_in(
        &l,
        OWNER,
        &org,
        "PATCH",
        &third,
        Some(json!({ "title": "Tech Agent" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["title"], "Tech Agent");
    let r = as_in(
        &l,
        STRANGER,
        &org,
        "PATCH",
        &third,
        Some(json!({ "title": "Intern" })),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "a member titles only itself"
    );
    let own = format!("/api/members/{STRANGER}");
    let r = as_in(
        &l,
        STRANGER,
        &org,
        "PATCH",
        &own,
        Some(json!({ "title": "Sales" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = as_in(
        &l,
        STRANGER,
        &org,
        "PATCH",
        &own,
        Some(json!({ "role": "owner" })),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "a title is not a role change"
    );
    let r = as_in(
        &l,
        OWNER,
        &org,
        "PATCH",
        &third,
        Some(json!({ "title": "x".repeat(61) })),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = as_in(&l, OWNER, &org, "PATCH", &third, Some(json!({}))).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    let r: Reply = as_in(&l, OWNER, &org, "GET", "/api/members", None).await;
    let members = r.body["members"].as_array().unwrap();
    let title = |u: &str| members.iter().find(|m| m["user_id"] == u).unwrap()["title"].clone();
    assert_eq!(title(THIRD), "Tech Agent");
    assert_eq!(title(STRANGER), "Sales");
    assert_eq!(title(OWNER), Value::Null);
    assert_eq!(
        members.len(),
        3,
        "no implicit founder in an Org: {members:?}"
    );
    let list = orgs(&l, THIRD, None).await;
    assert_eq!(find(&list, &org)["title"], "Tech Agent");

    let r = as_in(
        &l,
        OWNER,
        &org,
        "PATCH",
        &third,
        Some(json!({ "title": "" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["title"], Value::Null);
}

async fn migrating_a_pre_orgs_database_twice_backfills_founders_once(pg: bool) {
    let Some(l) = with_third_on(pg).await else {
        return;
    };
    lab::add_user(l.ctx.users.as_ref(), l.ctx.sessions.as_ref(), "usr_gone04").await;
    l.exec("DELETE FROM auth.tenants", &[]).await;
    l.exec(
        "DELETE FROM auth.tenant_members WHERE tenant_id = user_id",
        &[],
    )
    .await;
    l.exec(
        "INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at) \
         VALUES ('usr_gone04', 'usr_gone04', 'none', 0, 0)",
        &[],
    )
    .await;
    l.exec(
        "DELETE FROM engine.migrations WHERE module = 'auth' AND version >= 27",
        &[],
    )
    .await;

    for _ in 0..2 {
        l.migrate().await;
    }
    let lab = &l;
    let role = |user: &'static str| async move {
        lab.texts(
            "SELECT role FROM auth.tenant_members WHERE tenant_id = ? AND user_id = ?",
            &[user, user],
        )
        .await
    };
    assert_eq!(role(OWNER).await, ["owner"]);
    assert_eq!(role(THIRD).await, ["owner"]);
    assert_eq!(
        role("usr_gone04").await,
        ["none"],
        "a removed founder stays removed"
    );

    let name = l
        .texts(
            "SELECT name FROM auth.tenants WHERE tenant_id = ?",
            &[OWNER],
        )
        .await;
    assert!(!name[0].is_empty());
    assert_eq!(
        l.texts("SELECT did FROM auth.tenants WHERE tenant_id = ?", &[OWNER])
            .await,
        [format!("did:web:identity.example.test:{OWNER}")]
    );
    assert_eq!(
        l.texts("SELECT CAST(COUNT(*) AS TEXT) FROM auth.tenants", &[])
            .await,
        ["4"],
        "one per user, none duplicated"
    );
    l.finish().await;
}

#[tokio::test]
async fn migrating_a_pre_orgs_database_twice_backfills_founders_once_sqlite() {
    migrating_a_pre_orgs_database_twice_backfills_founders_once(false).await;
}

#[tokio::test]
async fn migrating_a_pre_orgs_database_twice_backfills_founders_once_pg() {
    migrating_a_pre_orgs_database_twice_backfills_founders_once(true).await;
}

#[tokio::test]
async fn an_agent_lives_under_an_org_and_the_org_did_resolves() {
    let l = with_third().await;
    let org = create(&l, OWNER, "Acme").await;
    for table in ["agent_blueprints", "agent_instances"] {
        let refs: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT \"table\" FROM pragma_foreign_key_list('{table}', 'auth')"
        ))
        .fetch_all(&l.pool)
        .await
        .unwrap();
        assert!(
            !refs.iter().any(|t| t == "users"),
            "{table} still references users"
        );
    }

    let bp = blueprint(&l, OWNER, &org).await;
    assert_eq!(bp.status, StatusCode::CREATED, "{:?}", bp.body);
    let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
    let inst = as_in(
        &l,
        OWNER,
        &org,
        "POST",
        &format!(
            "/api/agent-blueprints/{}/instances",
            bp.body["id"].as_str().unwrap()
        ),
        Some(json!({ "display_name": "Ops", "public_key": lab::public(&key) })),
    )
    .await;
    assert_eq!(inst.status, StatusCode::CREATED, "{:?}", inst.body);
    let did = inst.body["did"].as_str().unwrap();
    assert!(
        did.starts_with(&format!("did:web:identity.example.test:{org}:")),
        "{did}"
    );
    assert_eq!(find(&orgs(&l, OWNER, None).await, &org)["agent_count"], 1);

    let did = format!("did:web:identity.example.test:{org}");
    assert_eq!(super::org_screens::did_document(&l, &did).await["id"], did);
}

#[tokio::test]
async fn naming_the_personal_org_takes_its_owner_and_records_its_did() {
    let l = with_third().await;
    let name = |who: &'static str, n: &'static str| {
        let l = &l;
        async move {
            l.call(
                "PUT",
                "/api/me/org",
                Auth::Session(who),
                Some(json!({ "name": n })),
            )
            .await
            .status
        }
    };
    assert_eq!(name(OWNER, "Harbour Co").await, StatusCode::OK);
    let row = sqlx::query("SELECT name, did FROM auth.tenants WHERE tenant_id = ?")
        .bind(OWNER)
        .fetch_one(&l.pool)
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("name"), "Harbour Co");
    assert_eq!(
        row.get::<Option<String>, _>("did"),
        Some(format!("did:web:identity.example.test:{OWNER}"))
    );

    join_org(&l, OWNER, OWNER, THIRD, "member").await;
    let r = as_in(
        &l,
        OWNER,
        OWNER,
        "PATCH",
        &format!("/api/members/{THIRD}"),
        Some(json!({ "role": "owner" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let r = l
        .call(
            "POST",
            &format!("/api/orgs/{OWNER}/leave"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{:?}", r.body);
    assert_eq!(
        name(OWNER, "Taken").await,
        StatusCode::NOT_FOUND,
        "a founder who left names it no more"
    );
    assert_eq!(
        find(&orgs(&l, THIRD, None).await, OWNER)["name"],
        "Harbour Co"
    );
}

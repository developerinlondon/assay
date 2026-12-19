//! Access follows grants, not membership or the home Org: a principal with
//! no grant in an Org gets 404 there, one whose grants lack the permission
//! 403, and agents and people are judged alike.

use super::lab::{Auth, Lab, OWNER, STRANGER};
use super::orgs::{accept_invite, create, join_org};
use super::{THIRD, as_in, with_third};
use axum::http::StatusCode;
use serde_json::{Value, json};

const NOT_FOUND: StatusCode = StatusCode::NOT_FOUND;
const FORBIDDEN: StatusCode = StatusCode::FORBIDDEN;
const OK: StatusCode = StatusCode::OK;

#[derive(Clone, Copy)]
enum Who<'a> {
    Agent(&'a str),
    Human(&'a str),
}

async fn call(l: &Lab, who: Who<'_>, org: Option<&str>, method: &str, uri: &str) -> StatusCode {
    let auth = match who {
        Who::Agent(token) => Auth::Bearer(token),
        Who::Human(user) => Auth::Session(user),
    };
    let body = (method != "GET").then(|| json!({ "name": "Renamed" }));
    l.call_in(method, uri, auth, org, body).await.status
}

/// The owner grants (`POST`) or revokes (`DELETE`) `policy` in `org`.
async fn change(
    l: &Lab,
    method: &str,
    org: &str,
    principal: &str,
    policy: &str,
    object: Option<(&str, &str)>,
) -> StatusCode {
    let object = object.map_or(Value::Null, |(kind, id)| json!({ "kind": kind, "id": id }));
    let body = json!({ "principal": principal, "policy": policy, "object": object });
    as_in(l, OWNER, org, method, "/api/authz-grants", Some(body))
        .await
        .status
}

async fn agent_token(l: &Lab) -> (String, String) {
    let agent = l.agent(OWNER, "ada", 1).await;
    let token = l.token(&agent.did, &agent.key).await;
    (agent.did, token)
}

/// What `who` sees around a members.read grant on Org `b` it is no member of.
async fn narrow_reader(l: &Lab, who: Who<'_>, principal: &str, b: &str) -> Vec<StatusCode> {
    let rename = format!("/api/orgs/{b}");
    let mut seen = vec![call(l, who, Some(b), "GET", "/api/members").await];
    let granted = change(l, "POST", b, principal, "action:members.read", None).await;
    assert_eq!(granted, StatusCode::CREATED);
    seen.push(call(l, who, Some(b), "GET", "/api/members").await);
    seen.push(call(l, who, Some(b), "PATCH", &rename).await);
    seen.push(call(l, who, Some(OWNER), "GET", "/api/members").await);
    let revoked = change(l, "DELETE", b, principal, "action:members.read", None).await;
    assert_eq!(revoked, StatusCode::NO_CONTENT);
    seen.push(call(l, who, Some(b), "GET", "/api/members").await);
    seen
}

#[tokio::test]
async fn a_grant_alone_opens_an_org_to_an_agent_or_a_person_alike() {
    let l = with_third().await;
    let b = create(&l, OWNER, "B").await;
    let (did, token) = agent_token(&l).await;
    let want = vec![NOT_FOUND, OK, FORBIDDEN, NOT_FOUND, NOT_FOUND];
    let agent = narrow_reader(&l, Who::Agent(&token), &did, &b).await;
    assert_eq!(
        agent, want,
        "no grant, members.read, no rename, not home, revoked"
    );
    let human = narrow_reader(&l, Who::Human(THIRD), THIRD, &b).await;
    assert_eq!(human, agent, "a person with the same grants sees the same");
}

#[tokio::test]
async fn a_grant_in_the_home_org_reaches_no_other_org() {
    let l = with_third().await;
    let b = create(&l, OWNER, "B").await;
    let (did, token) = agent_token(&l).await;
    let who = Who::Agent(&token);
    let granted = change(&l, "POST", OWNER, &did, "action:members.read", None).await;
    assert_eq!(granted, StatusCode::CREATED);
    assert_eq!(call(&l, who, Some(OWNER), "GET", "/api/members").await, OK);
    assert_eq!(
        call(&l, who, None, "GET", "/api/members").await,
        OK,
        "an agent defaults to its home Org"
    );
    assert_eq!(
        call(&l, who, Some(&b), "GET", "/api/members").await,
        NOT_FOUND
    );
}

#[tokio::test]
async fn an_object_grant_opens_that_object_and_no_other() {
    let l = with_third().await;
    let b = create(&l, OWNER, "B").await;
    let owner = format!("/api/members/{OWNER}");
    let third = format!("/api/members/{THIRD}");
    let object = Some(("member", OWNER));
    let granted = change(&l, "POST", &b, THIRD, "action:members.read", object).await;
    assert_eq!(granted, StatusCode::CREATED);
    let who = Who::Human(THIRD);
    assert_eq!(call(&l, who, Some(&b), "GET", &owner).await, OK);
    assert_eq!(call(&l, who, Some(&b), "GET", &third).await, FORBIDDEN);
    assert_eq!(
        call(&l, who, Some(&b), "GET", "/api/members").await,
        FORBIDDEN
    );
}

#[tokio::test]
async fn revoking_the_role_grant_leaves_narrow_grants_working() {
    let l = with_third().await;
    let b = create(&l, OWNER, "B").await;
    join_org(&l, OWNER, &b, THIRD, "member").await;
    let who = Who::Human(THIRD);
    assert_eq!(call(&l, who, Some(&b), "GET", "/api/members").await, OK);
    let object = Some(("member", OWNER));
    let granted = change(&l, "POST", &b, THIRD, "action:members.read", object).await;
    assert_eq!(granted, StatusCode::CREATED);
    let revoked = change(&l, "DELETE", &b, THIRD, "role:member", None).await;
    assert_eq!(revoked, StatusCode::NO_CONTENT);
    assert_eq!(
        call(&l, who, Some(&b), "GET", "/api/members").await,
        FORBIDDEN
    );
    let owner = format!("/api/members/{OWNER}");
    assert_eq!(call(&l, who, Some(&b), "GET", &owner).await, OK);
}

#[tokio::test]
async fn an_agent_in_two_orgs_acts_in_both_and_leaving_one_keeps_the_other() {
    let l = with_third().await;
    let b = create(&l, OWNER, "B").await;
    let (did, token) = agent_token(&l).await;
    let store = l.ctx.console.as_ref().unwrap();
    for org in [OWNER, b.as_str()] {
        store.put_member(org, &did, "member", 1.0).await.unwrap();
    }
    let who = Who::Agent(&token);
    for org in [OWNER, b.as_str()] {
        let seen = call(&l, who, Some(org), "GET", "/api/members").await;
        assert_eq!(seen, OK, "{org}");
    }
    let left = l
        .call_in(
            "POST",
            &format!("/api/orgs/{b}/leave"),
            Auth::Bearer(&token),
            None,
            None,
        )
        .await;
    assert_eq!(left.status, StatusCode::NO_CONTENT, "{:?}", left.body);
    assert_eq!(
        call(&l, who, Some(&b), "GET", "/api/members").await,
        NOT_FOUND
    );
    assert_eq!(call(&l, who, Some(OWNER), "GET", "/api/members").await, OK);
}

/// `THIRD`'s answer on an Admin route in `b`.
async fn admin_route(l: &Lab, b: &str) -> StatusCode {
    call(l, Who::Human(THIRD), Some(b), "GET", "/api/authz-grants").await
}

#[tokio::test]
async fn a_granted_role_goes_when_the_member_is_demoted_or_removed() {
    let l = with_third().await;
    let b = create(&l, OWNER, "B").await;
    join_org(&l, OWNER, &b, THIRD, "member").await;
    let member = format!("/api/members/{THIRD}");
    for (step, body, want) in [
        ("PATCH", Some(json!({ "role": "member" })), FORBIDDEN),
        ("PATCH", Some(json!({ "role": "viewer" })), FORBIDDEN),
        ("DELETE", None, NOT_FOUND),
    ] {
        let granted = change(&l, "POST", &b, THIRD, "role:admin", None).await;
        assert_eq!(granted, StatusCode::CREATED, "{step}");
        assert_eq!(admin_route(&l, &b).await, OK, "{step}");
        let r = as_in(&l, OWNER, &b, step, &member, body).await;
        assert!(r.status.is_success(), "{step}: {:?}", r.body);
        assert_eq!(admin_route(&l, &b).await, want, "after {step}");
    }
    let again = as_in(&l, OWNER, &b, "DELETE", &member, None).await;
    assert_eq!(again.status, NOT_FOUND, "{:?}", again.body);
}

/// An Org `b` with `THIRD` and `STRANGER` as members, `THIRD` also granted `policy`.
async fn two_members_and(policy: &str) -> (Lab, String) {
    let l = with_third().await;
    let b = create(&l, OWNER, "B").await;
    join_org(&l, OWNER, &b, THIRD, "member").await;
    join_org(&l, OWNER, &b, STRANGER, "member").await;
    let granted = change(&l, "POST", &b, THIRD, policy, None).await;
    assert_eq!(granted, StatusCode::CREATED);
    (l, b)
}

#[tokio::test]
async fn a_transfer_leaves_the_old_owner_admin_whatever_it_was_granted() {
    let (l, b) = two_members_and("role:owner").await;
    let to = json!({ "to_user_id": STRANGER });
    let asked = as_in(
        &l,
        THIRD,
        &b,
        "POST",
        "/api/danger/transfer-ownership",
        Some(to),
    )
    .await;
    let token = json!({ "confirm_token": asked.body["confirm_token"] });
    let confirm = "/api/danger/transfer-ownership/confirm";
    let r = as_in(&l, THIRD, &b, "POST", confirm, Some(token)).await;
    assert_eq!(r.status, OK, "{:?}", r.body);
    let again = json!({ "to_user_id": OWNER });
    let r = as_in(
        &l,
        THIRD,
        &b,
        "POST",
        "/api/danger/transfer-ownership",
        Some(again),
    )
    .await;
    assert_eq!(r.status, FORBIDDEN, "no longer an owner: {:?}", r.body);
    assert_eq!(admin_route(&l, &b).await, OK, "now an admin");
}

#[tokio::test]
async fn the_last_owner_grant_cannot_be_revoked() {
    let l = with_third().await;
    let b = create(&l, OWNER, "B").await;
    let last = change(&l, "DELETE", &b, OWNER, "role:owner", None).await;
    assert_eq!(last, StatusCode::CONFLICT);
    assert_eq!(
        call(&l, Who::Human(OWNER), Some(&b), "GET", "/api/members").await,
        OK
    );
    let second = change(&l, "POST", &b, THIRD, "role:owner", None).await;
    assert_eq!(second, StatusCode::CREATED);
    let revoked = change(&l, "DELETE", &b, OWNER, "role:owner", None).await;
    assert_eq!(revoked, StatusCode::NO_CONTENT, "another owner remains");
}

#[tokio::test]
async fn no_one_grants_a_permission_it_does_not_hold() {
    let l = with_third().await;
    let b = create(&l, OWNER, "B").await;
    join_org(&l, OWNER, &b, THIRD, "member").await;
    let granted = change(&l, "POST", &b, THIRD, "action:authz.manage", None).await;
    assert_eq!(granted, StatusCode::CREATED);
    let body = json!({ "principal": THIRD, "policy": "role:owner" });
    let r = as_in(&l, THIRD, &b, "POST", "/api/authz-grants", Some(body)).await;
    assert_eq!(r.status, FORBIDDEN, "{:?}", r.body);
}

#[tokio::test]
async fn changing_roles_confers_no_permission_the_changer_lacks() {
    let (l, b) = two_members_and("action:members.role").await;
    for (who, role) in [(THIRD, "owner"), (THIRD, "admin"), (STRANGER, "admin")] {
        let uri = format!("/api/members/{who}");
        let body = json!({ "role": role });
        let r = as_in(&l, THIRD, &b, "PATCH", &uri, Some(body)).await;
        assert_eq!(r.status, FORBIDDEN, "{who} to {role}: {:?}", r.body);
    }
    let demote = json!({ "role": "member" });
    let r = as_in(
        &l,
        THIRD,
        &b,
        "PATCH",
        &format!("/api/members/{OWNER}"),
        Some(demote),
    )
    .await;
    assert_eq!(r.status, FORBIDDEN, "nor demotes an owner: {:?}", r.body);
    assert_eq!(admin_route(&l, &b).await, FORBIDDEN);
}

#[tokio::test]
async fn an_owner_being_purged_does_not_keep_the_org_owned() {
    let l = with_third().await;
    let b = create(&l, OWNER, "B").await;
    let second = change(&l, "POST", &b, THIRD, "role:owner", None).await;
    assert_eq!(second, StatusCode::CREATED);
    l.exec(
        "INSERT INTO auth.account_state (user_id, status, delete_after, erase, requested_at, updated_at)
         VALUES (?, 'purging', NULL, 0, 0, 0)",
        &[THIRD],
    )
    .await;
    let last = change(&l, "DELETE", &b, OWNER, "role:owner", None).await;
    assert_eq!(last, StatusCode::CONFLICT);
}

#[tokio::test]
async fn an_invite_cannot_replace_a_granted_role() {
    let l = with_third().await;
    let b = create(&l, OWNER, "B").await;
    let granted = change(&l, "POST", &b, THIRD, "role:admin", None).await;
    assert_eq!(granted, StatusCode::CREATED);
    let r = accept_invite(&l, OWNER, &b, THIRD, "member").await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{:?}", r.body);
    assert_eq!(admin_route(&l, &b).await, OK, "still an admin");
}

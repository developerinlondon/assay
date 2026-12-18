//! Access follows grants, not membership or the home Org: a principal with
//! no grant in an Org gets 404 there, one whose grants lack the permission
//! 403, and agents and people are judged alike.

use super::lab::{Auth, Lab, OWNER};
use super::orgs::{create, join_org};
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

async fn call(l: &Lab, who: Who<'_>, org: &str, method: &str, uri: &str) -> StatusCode {
    let auth = match who {
        Who::Agent(token) => Auth::Bearer(token),
        Who::Human(user) => Auth::Session(user),
    };
    let body = (method != "GET").then(|| json!({ "name": "Renamed" }));
    l.call_in(method, uri, auth, Some(org), body).await.status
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
    let mut seen = vec![call(l, who, b, "GET", "/api/members").await];
    let granted = change(l, "POST", b, principal, "action:members.read", None).await;
    assert_eq!(granted, StatusCode::CREATED);
    seen.push(call(l, who, b, "GET", "/api/members").await);
    seen.push(call(l, who, b, "PATCH", &rename).await);
    seen.push(call(l, who, OWNER, "GET", "/api/members").await);
    let revoked = change(l, "DELETE", b, principal, "action:members.read", None).await;
    assert_eq!(revoked, StatusCode::NO_CONTENT);
    seen.push(call(l, who, b, "GET", "/api/members").await);
    seen
}

#[tokio::test]
async fn a_grant_alone_opens_an_org_to_an_agent_or_a_person_alike() {
    let l = with_third().await;
    let b = create(&l, OWNER, "B").await;
    let (did, token) = agent_token(&l).await;
    let want = vec![NOT_FOUND, OK, FORBIDDEN, NOT_FOUND, NOT_FOUND];
    let agent = narrow_reader(&l, Who::Agent(&token), &did, &b).await;
    assert_eq!(agent, want, "no grant, members.read, no rename, not home, revoked");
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
    assert_eq!(call(&l, who, OWNER, "GET", "/api/members").await, OK);
    assert_eq!(call(&l, who, &b, "GET", "/api/members").await, NOT_FOUND);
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
    assert_eq!(call(&l, who, &b, "GET", &owner).await, OK);
    assert_eq!(call(&l, who, &b, "GET", &third).await, FORBIDDEN);
    assert_eq!(call(&l, who, &b, "GET", "/api/members").await, FORBIDDEN);
}

#[tokio::test]
async fn revoking_the_role_grant_leaves_narrow_grants_working() {
    let l = with_third().await;
    let b = create(&l, OWNER, "B").await;
    join_org(&l, OWNER, &b, THIRD, "member").await;
    let who = Who::Human(THIRD);
    assert_eq!(call(&l, who, &b, "GET", "/api/members").await, OK);
    let object = Some(("member", OWNER));
    let granted = change(&l, "POST", &b, THIRD, "action:members.read", object).await;
    assert_eq!(granted, StatusCode::CREATED);
    let revoked = change(&l, "DELETE", &b, THIRD, "role:member", None).await;
    assert_eq!(revoked, StatusCode::NO_CONTENT);
    assert_eq!(call(&l, who, &b, "GET", "/api/members").await, FORBIDDEN);
    let owner = format!("/api/members/{OWNER}");
    assert_eq!(call(&l, who, &b, "GET", &owner).await, OK);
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
        assert_eq!(call(&l, who, org, "GET", "/api/members").await, OK, "{org}");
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
    assert_eq!(call(&l, who, &b, "GET", "/api/members").await, NOT_FOUND);
    assert_eq!(call(&l, who, OWNER, "GET", "/api/members").await, OK);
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

//! Members, invites and danger-zone calls shared by the tenant console
//! tests.

#![allow(dead_code)]

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::harness::*;
use crate::lab::{self, Auth, Lab, OWNER, Reply};

pub const THIRD: &str = "usr_third03";

pub async fn with_third() -> Lab {
    with_third_on(false).await.unwrap()
}

/// [`with_third`] on SQLite, or on Postgres with `pg`; `None` when `pg` and
/// no server is configured.
pub async fn with_third_on(pg: bool) -> Option<Lab> {
    let l = console_lab_on(pg).await?;
    lab::add_user(l.ctx.users.as_ref(), l.ctx.sessions.as_ref(), THIRD).await;
    Some(l)
}

/// A call as `user` acting in `tenant`.
pub async fn as_in(
    l: &Lab,
    user: &str,
    tenant: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> Reply {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, format!("assay_session=sess_{user}"))
        .header("x-agentid-tenant", tenant);
    let req = match body {
        Some(b) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            req.body(Body::from(b.to_string()))
        }
        None => req.body(Body::empty()),
    }
    .unwrap();
    let resp = l.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    Reply {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

pub async fn invite(l: &Lab, by: &str, role: &str) -> Reply {
    l.call(
        "POST",
        "/api/members/invites",
        Auth::Session(by),
        Some(json!({ "role": role })),
    )
    .await
}

pub async fn join_as(l: &Lab, owner: &str, user: &str, role: &str) {
    let code = invite(l, owner, role).await.body["code"]
        .as_str()
        .unwrap()
        .to_string();
    let r = l
        .call(
            "POST",
            "/api/members/accept",
            Auth::Session(user),
            Some(json!({ "code": code })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
}

pub async fn ask(l: &Lab, who: &str, action: &str, body: Value) -> Reply {
    l.call(
        "POST",
        &format!("/api/danger/{action}"),
        Auth::Session(who),
        Some(body),
    )
    .await
}

pub async fn confirm(l: &Lab, who: &str, action: &str, token: &str) -> StatusCode {
    l.call(
        "POST",
        &format!("/api/danger/{action}/confirm"),
        Auth::Session(who),
        Some(json!({ "confirm_token": token })),
    )
    .await
    .status
}

pub async fn promote(l: &Lab, user: &str) {
    join_as(l, OWNER, user, "member").await;
    let r = l
        .call(
            "PATCH",
            &format!("/api/members/{user}"),
            Auth::Session(OWNER),
            Some(json!({ "role": "owner" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
}

pub async fn demote_founder(l: &Lab, role: &str) {
    let r = l
        .call(
            "PATCH",
            &format!("/api/members/{OWNER}"),
            Auth::Session(OWNER),
            Some(json!({ "role": role })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
}

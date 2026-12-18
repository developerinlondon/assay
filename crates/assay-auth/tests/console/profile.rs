//! Profile photos, agent renames, and renames in the tenant chain.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::harness::*;
use crate::lab::{Auth, Lab, OWNER, STRANGER};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

async fn put_photo(l: &Lab, user: &str, bytes: &[u8]) -> (StatusCode, Value) {
    let resp = l
        .app
        .clone()
        .oneshot(
            Request::put("/api/me/photo")
                .header("cookie", format!("assay_session=sess_{user}"))
                .header("content-type", "application/octet-stream")
                .body(Body::from(bytes.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn chained(events: &[Value], action: &str) -> bool {
    events
        .iter()
        .any(|e| e["action"] == action && e["seq"].as_i64().is_some())
}

#[tokio::test]
async fn a_person_sets_a_raster_photo_that_members_see() {
    let l = console_lab().await;
    assert_eq!(
        put_photo(&l, OWNER, b"<svg onload=alert(1)>").await.0,
        StatusCode::BAD_REQUEST
    );
    let mut big = PNG.to_vec();
    big.resize(16 * 1024 + 1, 0);
    assert_eq!(
        put_photo(&l, OWNER, &big).await.0,
        StatusCode::BAD_REQUEST,
        "capped at 16 KiB"
    );
    let (status, body) = put_photo(&l, OWNER, PNG).await;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    assert!(
        body["photo"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
    let members = l
        .call("GET", "/api/members", Auth::Session(OWNER), None)
        .await;
    assert_eq!(members.body["members"][0]["photo"], body["photo"]);
    let me = l
        .call("GET", "/api/whoami", Auth::Session(OWNER), None)
        .await;
    assert_eq!(me.body["photo"], body["photo"], "{:?}", me.body);
    assert!(chained(
        &audit(&l, Auth::Session(OWNER), "").await,
        "account.photo_set"
    ));
    let r = l
        .call("DELETE", "/api/me/photo", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = l
        .call("DELETE", "/api/me/photo", Auth::Session(OWNER), None)
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let me = l
        .call("GET", "/api/whoami", Auth::Session(OWNER), None)
        .await;
    assert!(me.body["photo"].is_null());
}

#[tokio::test]
async fn an_owner_renames_an_agent_and_every_rename_is_chained() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let path = format!("/api/agent-instances/{}/name", ada.id);
    let r = l
        .call(
            "PATCH",
            &path,
            Auth::Session(STRANGER),
            Some(json!({ "display_name": "Eve" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "another tenant's agent");
    let got = l
        .call(
            "GET",
            &format!("/api/agent-instances/{}", ada.id),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(
        got.body["display_name"], "ada",
        "a stranger's rename changes nothing"
    );
    let r = l
        .call(
            "PATCH",
            &path,
            Auth::Session(OWNER),
            Some(json!({ "display_name": "  " })),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = l
        .call(
            "PATCH",
            &path,
            Auth::Session(OWNER),
            Some(json!({ "display_name": "Ada Lovelace" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["display_name"], "Ada Lovelace");
    let got = l
        .call(
            "GET",
            &format!("/api/agent-instances/{}", ada.id),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(got.body["display_name"], "Ada Lovelace");

    assert_eq!(
        group(&l, Auth::Session(OWNER), "crew").await,
        StatusCode::CREATED
    );
    let r = l
        .call(
            "PATCH",
            "/api/groups/crew",
            Auth::Session(OWNER),
            Some(json!({ "name": "Crew" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let r = l
        .call(
            "PUT",
            "/api/profile",
            Auth::Session(OWNER),
            Some(json!({ "display_name": "Nayeem" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);

    let events = audit(&l, Auth::Session(OWNER), "").await;
    for action in ["agent.renamed", "authz.group.rename", "account.renamed"] {
        assert!(chained(&events, action), "{action} is in the chain");
    }
    assert_eq!(
        events
            .iter()
            .filter(|e| e["action"] == "agent.renamed")
            .count(),
        1,
        "one rename, one row"
    );
    let renamed = events
        .iter()
        .find(|e| e["action"] == "account.renamed")
        .unwrap();
    assert!(
        !renamed.to_string().contains("Nayeem"),
        "a person's name never enters the audit: {renamed:?}"
    );
    assert_eq!(renamed["detail"]["changed"], json!(["display_name"]));
}

#[tokio::test]
async fn a_rename_to_the_same_name_is_not_audited() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    for _ in 0..2 {
        let r = l
            .call(
                "PATCH",
                &format!("/api/agent-instances/{}/name", ada.id),
                Auth::Session(OWNER),
                Some(json!({ "display_name": "ada" })),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
        let r = l
            .call(
                "PUT",
                "/api/profile",
                Auth::Session(OWNER),
                Some(json!({ "display_name": "Nayeem" })),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    }
    let events = audit(&l, Auth::Session(OWNER), "").await;
    let named = |action: &str| events.iter().filter(|e| e["action"] == action).count();
    assert_eq!(named("account.renamed"), 1, "only the first profile rename");
    assert_eq!(named("agent.renamed"), 0, "the agent already had that name");
}

#[tokio::test]
async fn admin_key_writes_are_chained_in_every_tenant_they_touch() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let eve = l.agent(STRANGER, "eve", 2).await;
    let tuple = json!({
        "object_type": "agentid_agent", "object_id": ada.did, "relation": "message_send",
        "subject_type": "agentid_agent", "subject_id": eve.did,
    });
    let r = l
        .call(
            "POST",
            "/api/admin/zanzibar/tuples",
            Auth::Bearer(crate::lab::ADMIN_KEY),
            Some(tuple.clone()),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let key_id = &assay_auth::agent_lifecycle::proof::sha256_hex(crate::lab::ADMIN_KEY)[..12];
    for who in [OWNER, STRANGER] {
        let events = audit(&l, Auth::Session(who), "").await;
        let row = events
            .iter()
            .find(|e| e["action"] == "admin.tuple.write")
            .unwrap_or_else(|| panic!("{who} sees no admin write: {events:?}"));
        assert_eq!(row["actor"], format!("admin:{key_id}").as_str());
        assert_eq!(row["source"], "admin");
        assert!(row["seq"].as_i64().is_some(), "chained");
        assert!(row["detail"]["before"].is_null());
        assert_eq!(row["detail"]["after"]["subject_id"], eve.did.as_str());
        assert!(
            !row.to_string().contains(crate::lab::ADMIN_KEY),
            "the key itself is never written"
        );
    }
    let r = l
        .call(
            "DELETE",
            "/api/admin/zanzibar/tuples",
            Auth::Bearer(crate::lab::ADMIN_KEY),
            Some(tuple),
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = l
        .call(
            "PUT",
            &format!("/api/admin/users/{OWNER}"),
            Auth::Bearer(crate::lab::ADMIN_KEY),
            Some(json!({ "display_name": "Renamed" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let events = audit(&l, Auth::Session(OWNER), "").await;
    let deleted = events
        .iter()
        .find(|e| e["action"] == "admin.tuple.delete")
        .expect("delete row");
    assert_eq!(deleted["detail"]["before"]["object_id"], ada.did.as_str());
    let updated = events
        .iter()
        .find(|e| e["action"] == "admin.user.update")
        .expect("user update row");
    assert!(
        !updated["detail"].to_string().contains("Renamed")
            && !updated["detail"]
                .to_string()
                .contains(&format!("\"{OWNER}\"")),
        "names stay out of the detail: {updated:?}"
    );
    assert_eq!(
        updated["detail"]["after"]["changed"],
        json!(["display_name"])
    );
    let v = l
        .call(
            "POST",
            "/api/audit/verify",
            Auth::Session(OWNER),
            Some(json!({})),
        )
        .await;
    assert_eq!(v.body["ok"], true, "{:?}", v.body);
}

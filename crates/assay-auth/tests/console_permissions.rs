//! The permissions console API: agent details, per-action grants, the
//! messaging matrix, staged changes and the audit search. Each test pins a
//! rule the screens rely on: nothing staged is live, the matrix agrees with
//! enforcement, and nothing reaches into another tenant.

#![cfg(all(
    feature = "backend-sqlite",
    feature = "auth-oidc-provider",
    feature = "auth-zanzibar"
))]

#[path = "console/admin_agents.rs"]
mod admin_agents;
mod common;
#[path = "console/harness.rs"]
mod harness;
#[path = "lifecycle/lab.rs"]
mod lab;
#[path = "console/route_table.rs"]
mod route_table;

use assay_auth::zanzibar::SubjectRef;
use axum::http::StatusCode;
use harness::*;
use lab::{Auth, Lab, OWNER, STRANGER};
use serde_json::{Value, json};

const BASE: &str = "/api/permissions";

async fn get(l: &Lab, who: &str, path: &str) -> lab::Reply {
    l.call("GET", &format!("{BASE}{path}"), Auth::Session(who), None)
        .await
}

async fn stage(l: &Lab, who: &str, changes: Value) -> lab::Reply {
    l.call(
        "POST",
        &format!("{BASE}/changes"),
        Auth::Session(who),
        Some(json!({ "changes": changes })),
    )
    .await
}

async fn apply(l: &Lab, who: &str, note: &str) -> lab::Reply {
    l.call(
        "POST",
        &format!("{BASE}/changes/apply"),
        Auth::Session(who),
        Some(json!({ "note": note })),
    )
    .await
}

fn send(sender: &str, recipient: &str, after: &str) -> Value {
    json!({ "kind": "message", "sender": sender, "recipient": recipient, "after": after })
}

fn action(subject: &str, name: &str, after: &str) -> Value {
    json!({ "kind": "action", "subject": subject, "service": "peg", "action": name, "after": after })
}

fn row<'a>(grants: &'a Value, service: &str, name: &str) -> &'a Value {
    let svc = grants["services"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["slug"] == service)
        .unwrap();
    svc["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == name)
        .unwrap()
}

#[tokio::test]
async fn staged_changes_are_not_live_until_applied_with_a_note() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let b = l.agent(OWNER, "bob", 2).await;

    let r = stage(
        &l,
        OWNER,
        json!([
            send(&a.did, &b.did, "allow"),
            action(&a.did, "cost.report", "allow")
        ]),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    assert_eq!(r.body["count"], 2);
    assert!(
        !may_message(&l, &b.did, SubjectRef::direct("agentid_agent", &a.did)).await,
        "a staged send must not be enforced"
    );
    let grants = get(&l, OWNER, &format!("/agents/{}/grants", a.id))
        .await
        .body;
    assert_eq!(row(&grants, "peg", "cost.report")["setting"], "deny");
    assert_eq!(
        row(&grants, "peg", "cost.report")["pending"]["after"],
        "allow"
    );

    for blank in ["", "   "] {
        let r = apply(&l, OWNER, blank).await;
        assert_eq!(
            r.status,
            StatusCode::BAD_REQUEST,
            "an empty note is refused"
        );
    }
    assert!(!may_message(&l, &b.did, SubjectRef::direct("agentid_agent", &a.did)).await);

    let r = apply(&l, OWNER, "Open ada to bob").await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["applied"], 2);
    assert!(may_message(&l, &b.did, SubjectRef::direct("agentid_agent", &a.did)).await);
    let grants = get(&l, OWNER, &format!("/agents/{}/grants", a.id))
        .await
        .body;
    let cost = row(&grants, "peg", "cost.report");
    assert_eq!(cost["setting"], "allow");
    assert_eq!(cost["effective"]["result"], "allow");
    assert_eq!(grants["pending_count"], 0);

    let events = audit(&l, Auth::Session(OWNER), "?kind=grant").await;
    assert_eq!(events.len(), 2);
    assert!(
        events
            .iter()
            .all(|e| e["detail"]["note"] == "Open ada to bob")
    );
}

#[tokio::test]
async fn review_shows_before_after_and_impact_and_removal_reverts() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let b = l.agent(OWNER, "bob", 2).await;
    assert_eq!(
        group(&l, Auth::Session(OWNER), "blue").await,
        StatusCode::CREATED
    );
    assert_eq!(
        group(&l, Auth::Session(OWNER), "silver").await,
        StatusCode::CREATED
    );
    join(&l, Auth::Session(OWNER), "blue", &agent_subject(&a.did)).await;
    join(&l, Auth::Session(OWNER), "silver", &agent_subject(&b.did)).await;

    stage(&l, OWNER, json!([send(&a.did, &b.did, "allow")])).await;
    let review = get(&l, OWNER, "/changes/review").await.body;
    let change = &review["changes"][0];
    assert_eq!(change["before"]["label"], "deny (no tuple)");
    assert_eq!(change["after"]["label"], "allow");
    let lead = review["impact"][0]["lead"].as_str().unwrap();
    assert_eq!(lead, "ada will be able to message bob.");
    let text = review["impact"][0]["text"].as_str().unwrap();
    assert!(text.contains("First blue \u{2192} silver path"), "{text}");
    assert!(text.contains("bob's replies to ada stay denied"), "{text}");

    apply(&l, OWNER, "first").await;
    stage(&l, OWNER, json!([send(&a.did, &b.did, "remove")])).await;
    let r = apply(&l, OWNER, "revert").await;
    assert_eq!(r.body["applied"], 1);
    assert!(!may_message(&l, &b.did, SubjectRef::direct("agentid_agent", &a.did)).await);
}

#[tokio::test]
async fn an_unchanged_stage_is_dropped_without_a_grant_event() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    stage(&l, OWNER, json!([action(&a.did, "items.read", "remove")])).await;
    let review = get(&l, OWNER, "/changes/review").await.body;
    assert_eq!(review["changes"][0]["unchanged"], true);
    assert_eq!(review["impact"], json!([]));
    let r = apply(&l, OWNER, "noop").await;
    assert_eq!(
        (r.body["applied"].clone(), r.body["unchanged"].clone()),
        (json!(0), json!(1))
    );
    assert!(
        audit(&l, Auth::Session(OWNER), "?kind=grant")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn staging_the_same_target_replaces_it_and_discard_removes_it() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    stage(&l, OWNER, json!([action(&a.did, "items.read", "allow")])).await;
    let again = stage(&l, OWNER, json!([action(&a.did, "items.read", "remove")])).await;
    assert_eq!(again.body["count"], 1);
    let id = again.body["changes"][0]["id"].as_str().unwrap().to_string();
    let gone = l
        .call(
            "DELETE",
            &format!("{BASE}/changes/{id}"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    assert_eq!(get(&l, OWNER, "/changes").await.body["count"], 0);
    stage(&l, OWNER, json!([action(&a.did, "items.read", "allow")])).await;
    let all = l
        .call(
            "DELETE",
            &format!("{BASE}/changes"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(all.body["discarded"], 1);
}

#[tokio::test]
async fn scope_and_expiry_are_recorded_and_the_impact_names_the_narrowing() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    stage(
        &l,
        OWNER,
        json!([action(&a.did, "planning.manage", "allow")]),
    )
    .await;
    apply(&l, OWNER, "all projects").await;
    let soon = lab::now() as f64 + 86_400.0 * 30.0;
    stage(
        &l,
        OWNER,
        json!([{
            "kind": "action", "subject": a.did, "service": "peg", "action": "planning.manage",
            "after": "allow", "scope": "AgentID Platform only", "expires_at": soon,
        }]),
    )
    .await;
    let review = get(&l, OWNER, "/changes/review").await.body;
    let c = &review["changes"][0];
    assert_eq!(c["scope"]["after"], "AgentID Platform only");
    assert_eq!(c["scope"]["changed"], true);
    assert_eq!(review["impact"][0]["lead"], "ada will lose planning.manage");
    assert_eq!(
        review["impact"][0]["text"],
        "on every Peg project except AgentID Platform only."
    );
    apply(&l, OWNER, "narrow").await;
    let grants = get(&l, OWNER, &format!("/agents/{}/grants", a.id))
        .await
        .body;
    let r = row(&grants, "peg", "planning.manage");
    assert_eq!(r["scope"], "AgentID Platform only");
    assert_eq!(r["expires_at"].as_f64().unwrap(), soon);
}

#[tokio::test]
async fn a_team_default_resolves_for_members_and_is_not_an_explicit_grant() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    group(&l, Auth::Session(OWNER), "silver").await;
    join(&l, Auth::Session(OWNER), "silver", &agent_subject(&a.did)).await;
    let team = format!("agentid_group:{OWNER}/silver#member");
    stage(&l, OWNER, json!([action(&team, "items.comment", "allow")])).await;
    apply(&l, OWNER, "team default").await;

    let grants = get(&l, OWNER, &format!("/agents/{}/grants", a.id))
        .await
        .body;
    let r = row(&grants, "peg", "items.comment");
    assert_eq!(r["setting"], "inherit");
    assert_eq!(r["effective"]["result"], "allow");
    assert_eq!(r["effective"]["via"], "silver");
    assert_eq!(r["team_default"], true);
    assert_eq!(row(&grants, "peg", "items.read")["team_default"], false);
    let agents = get(&l, OWNER, "/agents").await.body;
    assert_eq!(
        agents["agents"][0]["grants"], 0,
        "team defaults are not counted"
    );
    assert_eq!(agents["agents"][0]["team"]["slug"], "silver");
}

#[tokio::test]
async fn the_matrix_agrees_with_enforcement_for_every_pair() {
    let l = console_lab().await;
    let mut agents = Vec::new();
    for (i, name) in ["ada", "bob", "cy", "di"].iter().enumerate() {
        agents.push(l.agent(OWNER, name, i as u8 + 1).await);
    }
    group(&l, Auth::Session(OWNER), "silver").await;
    join(
        &l,
        Auth::Session(OWNER),
        "silver",
        &agent_subject(&agents[0].did),
    )
    .await;
    join(
        &l,
        Auth::Session(OWNER),
        "silver",
        &agent_subject(&agents[1].did),
    )
    .await;
    let team = format!("agentid_group:{OWNER}/silver#member");
    for member in [0, 1] {
        assert_eq!(
            grant(
                &l,
                Auth::Session(OWNER),
                &agent_subject(&agents[member].did),
                &team
            )
            .await,
            StatusCode::CREATED
        );
    }
    assert_eq!(
        grant(
            &l,
            Auth::Session(OWNER),
            &agent_subject(&agents[3].did),
            &agent_subject(&agents[2].did)
        )
        .await,
        StatusCode::CREATED
    );

    let m = get(&l, OWNER, "/matrix").await.body;
    let edges: Vec<(String, String)> = m["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["from"].as_str().unwrap().into(),
                e["to"].as_str().unwrap().into(),
            )
        })
        .collect();
    for from in &agents {
        for to in &agents {
            if from.did == to.did {
                continue;
            }
            let enforced =
                may_message(&l, &to.did, SubjectRef::direct("agentid_agent", &from.did)).await;
            let listed = edges.contains(&(from.did.clone(), to.did.clone()));
            assert_eq!(listed, enforced, "{} -> {}", from.did, to.did);
        }
    }
    assert_eq!(m["stats"]["directed_pairs"], 12);
    assert_eq!(m["stats"]["allowed_pairs"], 3);
    assert_eq!(m["stats"]["tuples"], 3, "two team tuples and one direct");
}

#[tokio::test]
async fn editing_an_agent_records_details_moves_its_team_and_is_audited() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    group(&l, Auth::Session(OWNER), "silver").await;
    group(&l, Auth::Session(OWNER), "blue").await;
    join(&l, Auth::Session(OWNER), "blue", &agent_subject(&a.did)).await;
    let r = l
        .call(
            "PUT",
            &format!("{BASE}/agents/{}", a.id),
            Auth::Session(OWNER),
            Some(json!({
                "display_name": "Ada Prime", "description": "Plans work.", "role": "Lead",
                "tags": ["Planning", "repo.write", "planning"], "team": "silver",
                "catalog_id": "lab-ada", "runs_on": "lab", "runtime": "Claude Opus",
            })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["name"], "Ada Prime");
    assert_eq!(r.body["tags"], json!(["planning", "repo.write"]));
    assert_eq!(r.body["team"]["slug"], "silver");
    assert_eq!(r.body["catalog_id"], "lab-ada");
    assert_eq!(r.body["description"], "Plans work.");
    assert_eq!(r.body["model"], "Claude Opus");
    let blue = l
        .call("GET", "/api/groups/blue", Auth::Session(OWNER), None)
        .await;
    assert_eq!(blue.body["members"], json!([]), "leaving the old team");

    let events = audit(&l, Auth::Session(OWNER), "?kind=agent").await;
    assert_eq!(events[0]["action"], "agent.edited");
}

#[tokio::test]
async fn edit_input_is_validated_and_the_owner_must_be_a_manager() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    for body in [
        json!({ "display_name": "" }),
        json!({ "catalog_id": "Has Space" }),
        json!({ "tags": ["bad tag"] }),
        json!({ "team": "nope" }),
        json!({ "owner_user_id": STRANGER }),
        json!({ "unknown": 1 }),
    ] {
        let r = l
            .call(
                "PUT",
                &format!("{BASE}/agents/{}", a.id),
                Auth::Session(OWNER),
                Some(body.clone()),
            )
            .await;
        assert!(r.status.is_client_error(), "{body} gave {}", r.status);
    }
}

#[tokio::test]
async fn another_tenant_sees_and_changes_nothing() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let theirs = l.agent(STRANGER, "eve", 2).await;
    stage(&l, OWNER, json!([action(&a.did, "items.read", "allow")])).await;

    assert_eq!(get(&l, STRANGER, "/changes").await.body["count"], 0);
    let list = get(&l, STRANGER, "/agents").await.body;
    assert_eq!(list["agents"].as_array().unwrap().len(), 1);
    assert_eq!(
        get(&l, STRANGER, &format!("/agents/{}/grants", a.id))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let r = stage(&l, STRANGER, json!([send(&theirs.did, &a.did, "allow")])).await;
    assert_eq!(
        r.status,
        StatusCode::BAD_REQUEST,
        "a foreign agent is not a recipient"
    );
    let r = stage(&l, STRANGER, json!([action(&a.did, "items.read", "allow")])).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = l
        .call(
            "PUT",
            &format!("{BASE}/agents/{}", a.id),
            Auth::Session(STRANGER),
            Some(json!({ "role": "x" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(
        get(&l, OWNER, "/changes").await.body["count"],
        1,
        "the owner's stage is untouched"
    );
}

#[tokio::test]
async fn staging_rules_refuse_bad_targets() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let planned = json!({
        "kind": "action", "subject": a.did, "service": "browser-pool", "action": "lease.open", "after": "allow",
    });
    for change in [
        send(&a.did, &a.did, "allow"),
        action(&a.did, "no.such", "allow"),
        planned,
        json!({ "kind": "action", "subject": a.did, "service": "agentid-send", "action": "message.send", "after": "allow" }),
        json!({ "kind": "action", "subject": a.did, "service": "peg", "action": "items.read", "after": "allow", "expires_at": 1.0 }),
    ] {
        let r = stage(&l, OWNER, json!([change.clone()])).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{change}");
    }
    assert_eq!(
        stage(&l, OWNER, json!([])).await.status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn a_read_only_token_cannot_stage_or_apply_but_can_read() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let token = pat(&l, OWNER, &["grants:read"]).await;
    let call = |method: &'static str, path: String, body: Option<Value>| {
        let l = &l;
        let token = token.clone();
        async move { l.call(method, &path, Auth::Bearer(&token), body).await }
    };
    assert_eq!(
        call("GET", format!("{BASE}/agents"), None).await.status,
        StatusCode::OK
    );
    let staged = call(
        "POST",
        format!("{BASE}/changes"),
        Some(json!({ "changes": [action(&a.did, "items.read", "allow")] })),
    )
    .await;
    assert_eq!(staged.status, StatusCode::FORBIDDEN);
    let applied = call(
        "POST",
        format!("{BASE}/changes/apply"),
        Some(json!({ "note": "x" })),
    )
    .await;
    assert_eq!(applied.status, StatusCode::FORBIDDEN);
}

async fn search(l: &Lab, query: &str) -> Value {
    let r = l
        .call(
            "GET",
            &format!("/api/audit/search{query}"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    r.body
}

#[tokio::test]
async fn audit_search_filters_pages_and_counts() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let b = l.agent(OWNER, "bob", 2).await;
    for i in 0..3 {
        stage(
            &l,
            OWNER,
            json!([send(
                &a.did,
                &b.did,
                if i % 2 == 0 { "allow" } else { "remove" }
            )]),
        )
        .await;
        apply(&l, OWNER, &format!("round {i}")).await;
    }
    l.call(
        "PUT",
        &format!("{BASE}/agents/{}", a.id),
        Auth::Session(OWNER),
        Some(json!({ "role": "Lead" })),
    )
    .await;

    let all = search(&l, "").await;
    assert_eq!(all["total"], 11);
    assert_eq!(all["all"], 11);

    let added = search(&l, "?actions=grant.added").await;
    assert_eq!(added["total"], 2);
    assert!(
        added["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["action"] == "grant.added")
    );

    let both = search(&l, "?actions=grant.added,agent.edited").await;
    assert_eq!(both["total"], 3);

    let paged = search(&l, "?page_size=3&page=2").await;
    assert_eq!(
        (
            paged["pages"].clone(),
            paged["events"].as_array().unwrap().len()
        ),
        (json!(4), 3)
    );

    assert_eq!(search(&l, "?actor_type=agent").await["total"], 0);
    assert_eq!(search(&l, "?actor_type=human").await["total"], 11);
    assert_eq!(search(&l, "?result=deny").await["total"], 0);
    assert_eq!(
        search(&l, "?q=round%201").await["total"],
        1,
        "free text reaches the note"
    );
    assert_eq!(search(&l, "?target=agentid_agent").await["total"], 3);
    assert_eq!(
        search(&l, "?q=100%25").await["total"],
        0,
        "a percent sign is literal"
    );
    let future = lab::now() as f64 + 3600.0;
    assert_eq!(search(&l, &format!("?since={future}")).await["total"], 0);

    let grants = search(&l, "?actions=grant.added").await;
    let doc = &grants["events"][0]["event"];
    assert_eq!(doc["grant"]["effect"], "allow");
    assert_eq!(doc["note"], "round 2");
    assert_eq!(
        doc["target"]["subject"], a.did,
        "the subject is the bare DID"
    );
    assert_eq!(doc["target"]["service"], "agentid-send");
    assert!(doc["target"].get("object").is_none() && doc["target"].get("relation").is_none());

    let event = &all["events"][0]["event"];
    assert_eq!(event["tenant"], OWNER);
    assert_eq!(event["actor"]["type"], "human");
    assert!(event["ref"].as_str().unwrap().starts_with("aud_"));

    let facets = l
        .call("GET", "/api/audit/actions", Auth::Session(OWNER), None)
        .await;
    let names: Vec<&str> = facets.body["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["action"].as_str().unwrap())
        .collect();
    assert_eq!(names, [
        "agent.edited",
        "agents.manage",
        "grant.added",
        "grant.removed",
        "grants.manage"
    ]);
}

#[tokio::test]
async fn audit_search_is_scoped_to_the_tenant() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    l.call(
        "PUT",
        &format!("{BASE}/agents/{}", a.id),
        Auth::Session(OWNER),
        Some(json!({ "role": "Lead" })),
    )
    .await;
    let theirs = l
        .call("GET", "/api/audit/search", Auth::Session(STRANGER), None)
        .await;
    assert_eq!(theirs.body["total"], 0);
    assert_eq!(search(&l, "").await["total"], 2);
}

fn data_url(mime: &str, bytes: &[u8]) -> String {
    format!("data:{mime};base64,{}", data_encoding::BASE64.encode(bytes))
}

#[tokio::test]
async fn an_avatar_is_checked_for_type_size_and_script_and_stays_in_its_tenant() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let path = format!("{BASE}/agents/{}/avatar", a.id);
    let put = |who: &'static str, url: String| {
        let (l, path) = (&l, path.clone());
        async move {
            l.call(
                "PUT",
                &path,
                Auth::Session(who),
                Some(json!({ "data_url": url })),
            )
            .await
        }
    };
    let png = [b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 32]].concat();
    for bad in [
        data_url("image/png", b"not a png"),
        data_url("image/gif", &png),
        data_url("image/svg+xml", b"<svg><script>alert(1)</script></svg>"),
        data_url("image/svg+xml", b"just text"),
        data_url("image/png", &[png.clone(), vec![0u8; 256 * 1024]].concat()),
        "https://example.test/a.png".to_string(),
    ] {
        assert_eq!(
            put(OWNER, bad.clone()).await.status,
            StatusCode::BAD_REQUEST,
            "{}",
            &bad[..40.min(bad.len())]
        );
    }
    assert_eq!(
        put(STRANGER, data_url("image/png", &png)).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        put(OWNER, data_url("image/png", &png)).await.status,
        StatusCode::NO_CONTENT
    );
    let shown = get(&l, OWNER, &format!("/agents/{}", a.id)).await.body;
    assert_eq!(shown["avatar"], data_url("image/png", &png));
    let svg = data_url(
        "image/svg+xml",
        b"<svg xmlns='http://www.w3.org/2000/svg'/>",
    );
    assert_eq!(put(OWNER, svg).await.status, StatusCode::NO_CONTENT);
    let cleared = l.call("DELETE", &path, Auth::Session(OWNER), None).await;
    assert_eq!(cleared.status, StatusCode::NO_CONTENT);
    assert_eq!(
        get(&l, OWNER, &format!("/agents/{}", a.id)).await.body["avatar"],
        Value::Null
    );
}

#[tokio::test]
async fn an_agent_sets_and_clears_only_its_own_avatar() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let bob = l.agent(OWNER, "bob", 2).await;
    let ada_token = l.token(&ada.did, &ada.key).await;
    let png = data_url(
        "image/png",
        &[b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 32]].concat(),
    );
    let own = "/api/agents/me/avatar";
    let shown = |id: String| {
        let l = &l;
        async move { get(l, OWNER, &format!("/agents/{id}")).await.body["avatar"].clone() }
    };

    let set = l
        .call(
            "PUT",
            own,
            Auth::Bearer(&ada_token),
            Some(json!({ "data_url": png })),
        )
        .await;
    assert_eq!(set.status, StatusCode::NO_CONTENT);
    assert_eq!(shown(ada.id.clone()).await, png);
    assert_eq!(shown(bob.id.clone()).await, Value::Null, "bob is untouched");

    for bad in [
        data_url("image/png", b"not a png"),
        data_url("image/svg+xml", b"<svg><script>alert(1)</script></svg>"),
        "https://example.test/a.png".to_string(),
    ] {
        let r = l
            .call(
                "PUT",
                own,
                Auth::Bearer(&ada_token),
                Some(json!({ "data_url": bad })),
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
    }
    assert_eq!(
        shown(ada.id.clone()).await,
        png,
        "refused uploads change nothing"
    );

    let anon = l
        .call("PUT", own, Auth::None, Some(json!({ "data_url": png })))
        .await;
    assert_eq!(anon.status, StatusCode::UNAUTHORIZED);
    let admin = l
        .call(
            "PUT",
            own,
            Auth::Bearer(lab::ADMIN_KEY),
            Some(json!({ "data_url": png })),
        )
        .await;
    assert_eq!(admin.status, StatusCode::FORBIDDEN);
    let owner = l
        .call(
            "PUT",
            own,
            Auth::Session(OWNER),
            Some(json!({ "data_url": png })),
        )
        .await;
    assert_eq!(owner.status, StatusCode::FORBIDDEN);

    l.exec("UPDATE auth.perm_agent_details SET updated_at = 0", &[])
        .await;
    let cleared = l.call("DELETE", own, Auth::Bearer(&ada_token), None).await;
    assert_eq!(cleared.status, StatusCode::NO_CONTENT);
    assert_eq!(shown(ada.id).await, Value::Null);

    let other = format!("{BASE}/agents/{}/avatar", bob.id);
    let r = l
        .call(
            "PUT",
            &other,
            Auth::Bearer(&ada_token),
            Some(json!({ "data_url": png })),
        )
        .await;
    assert!(
        r.status.is_client_error(),
        "an agent cannot reach the owner route"
    );
    assert_eq!(shown(bob.id).await, Value::Null);
}

const SVG_OPEN: &str = "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 8 8'>";

#[tokio::test]
async fn an_svg_avatar_must_be_a_plain_picture_on_both_routes() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let token = l.token(&ada.did, &ada.key).await;
    let owner_path = format!("{BASE}/agents/{}/avatar", ada.id);
    let call = |own: bool, svg: String| {
        let (l, token, owner_path) = (&l, token.clone(), owner_path.clone());
        async move {
            let body = Some(json!({ "data_url": data_url("image/svg+xml", svg.as_bytes()) }));
            if own {
                l.call("PUT", "/api/agents/me/avatar", Auth::Bearer(&token), body)
                    .await
            } else {
                l.call("PUT", &owner_path, Auth::Session(OWNER), body).await
            }
            .status
        }
    };
    let hostile = [
        format!("{SVG_OPEN}<rect onload='x()' width='1' height='1'/></svg>"),
        format!("{SVG_OPEN}<g ONCLICK='x()'/></svg>"),
        format!("{SVG_OPEN}<foreignObject><div/></foreignObject></svg>"),
        format!("{SVG_OPEN}<image href='https://evil.test/a.png'/></svg>"),
        format!("{SVG_OPEN}<use href='https://evil.test/a.svg#x'/></svg>"),
        format!("{SVG_OPEN}<use xlink:href='//evil.test/a.svg#x'/></svg>"),
        format!("{SVG_OPEN}<rect fill='url(https://evil.test/p.svg#x)'/></svg>"),
        format!("{SVG_OPEN}<rect fill='u\\72l(https://evil.test)'/></svg>"),
        format!("{SVG_OPEN}<style>rect{{fill:url(https://evil.test)}}</style></svg>"),
        format!("{SVG_OPEN}<rect style='fill:red'/></svg>"),
        format!("{SVG_OPEN}<a href='javascript:x()'><rect/></a></svg>"),
        format!("{SVG_OPEN}<animate attributeName='href'/></svg>"),
        format!("{SVG_OPEN}<ScRiPt>x()</ScRiPt></svg>"),
        "<!DOCTYPE svg [<!ENTITY e 'x'>]><svg xmlns='http://www.w3.org/2000/svg'/>".to_string(),
        "<svg xmlns='http://www.w3.org/2000/svg'><rect></svg>".to_string(),
        format!("{SVG_OPEN}</svg><svg/>"),
        format!("{SVG_OPEN}<g><rect/></g></g></svg>"),
        format!("{SVG_OPEN}<g></rect></svg>"),
        format!("{SVG_OPEN}<rect width='1' width='2'/></svg>"),
        "<?xml version='1.0' encoding='UTF-16'?><svg xmlns='http://www.w3.org/2000/svg'/>"
            .to_string(),
        format!("{SVG_OPEN}{}</svg>", "<use href='#a'/>".repeat(33)),
    ];
    for svg in hostile {
        for own in [true, false] {
            assert_eq!(
                call(own, svg.clone()).await,
                StatusCode::BAD_REQUEST,
                "{svg}"
            );
        }
    }
    let fine = format!(
        "{SVG_OPEN}<defs><linearGradient id='g'><stop offset='0' stop-color='#fff'/></linearGradient></defs><circle cx='4' cy='4' r='3' fill='url(#g)'/><use href='#g'/><title>Ada &amp; co</title></svg>"
    );
    let limit = format!("{SVG_OPEN}{}</svg>", "<use href='#a'/>".repeat(32));
    assert_eq!(call(false, limit).await, StatusCode::NO_CONTENT);
    l.exec("UPDATE auth.perm_agent_details SET updated_at = 0", &[])
        .await;
    let decl = format!("<?xml version='1.0' encoding='utf-8'?>{SVG_OPEN}</svg>");
    assert_eq!(call(false, decl).await, StatusCode::NO_CONTENT);
    assert_eq!(call(false, fine.clone()).await, StatusCode::NO_CONTENT);
    l.exec("UPDATE auth.perm_agent_details SET updated_at = 0", &[])
        .await;
    assert_eq!(call(true, fine).await, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn an_agents_own_avatar_changes_are_rate_limited_and_never_clobber_other_details() {
    let l = console_lab().await;
    let ada = l.agent(OWNER, "ada", 1).await;
    let token = l.token(&ada.did, &ada.key).await;
    let png = data_url(
        "image/png",
        &[b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 8]].concat(),
    );
    let own = |method: &'static str, body: Option<Value>| {
        let (l, token) = (&l, token.clone());
        async move {
            l.call(method, "/api/agents/me/avatar", Auth::Bearer(&token), body)
                .await
                .status
        }
    };
    let edit = l
        .call(
            "PUT",
            &format!("{BASE}/agents/{}", ada.id),
            Auth::Session(OWNER),
            Some(json!({ "role": "reviewer" })),
        )
        .await;
    assert_eq!(edit.status, StatusCode::OK, "{:?}", edit.body);
    l.exec("UPDATE auth.perm_agent_details SET updated_at = 0", &[])
        .await;

    assert_eq!(
        own("PUT", Some(json!({ "data_url": png }))).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        own("DELETE", None).await,
        StatusCode::TOO_MANY_REQUESTS,
        "a second change inside ten seconds"
    );
    let shown = get(&l, OWNER, &format!("/agents/{}", ada.id)).await.body;
    assert_eq!(shown["avatar"], png, "the refused clear changed nothing");
    assert_eq!(
        shown["role"], "reviewer",
        "the avatar write left the role alone"
    );
    let perm = l.ctx.console.as_ref().unwrap().perm().unwrap();
    let held = perm
        .set_agent_avatar(OWNER, &ada.id, None, 1.0, 0.0)
        .await
        .unwrap();
    assert!(!held, "the write is conditional on the row's last change");
    assert_eq!(
        get(&l, OWNER, &format!("/agents/{}", ada.id)).await.body["avatar"],
        png
    );
    l.exec("UPDATE auth.perm_agent_details SET updated_at = 0", &[])
        .await;
    assert_eq!(own("DELETE", None).await, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_revoked_agent_or_a_suspended_tenant_cannot_use_the_self_route() {
    let l = console_lab().await;
    let png = data_url(
        "image/png",
        &[b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 8]].concat(),
    );
    let put = |token: String| {
        let (l, png) = (&l, png.clone());
        async move {
            l.call(
                "PUT",
                "/api/agents/me/avatar",
                Auth::Bearer(&token),
                Some(json!({ "data_url": png })),
            )
            .await
            .status
        }
    };
    let ada = l.agent(OWNER, "ada", 1).await;
    let token = l.token(&ada.did, &ada.key).await;
    let revoked = l
        .call(
            "POST",
            &format!("/api/agent-instances/{}/status", ada.id),
            Auth::Session(OWNER),
            Some(json!({ "status": "revoked" })),
        )
        .await;
    assert_eq!(revoked.status, StatusCode::OK);
    let status = put(token).await;
    assert!(
        matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
        "revoked agent got {status}"
    );

    let bob = l.agent(STRANGER, "bob", 2).await;
    let token = l.token(&bob.did, &bob.key).await;
    l.exec(
        "INSERT INTO auth.tenant_state (tenant_id, status, delete_after, requested_by, updated_at) VALUES (?, 'pending_deletion', 9999999999, 'x', 1)",
        &[STRANGER],
    )
    .await;
    let status = put(token).await;
    assert!(
        matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
        "agent of a suspended tenant got {status}"
    );
}

#[tokio::test]
async fn key_rotation_and_revocation_reach_the_audit_feed_with_the_user() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let fresh = lab::public(&ed25519_dalek::SigningKey::from_bytes(&[9; 32]));
    let rotated = l
        .call(
            "POST",
            &format!("/api/agent-instances/{}/rotate-key", a.id),
            Auth::Session(OWNER),
            Some(json!({ "public_key": fresh })),
        )
        .await;
    assert_eq!(rotated.status, StatusCode::OK, "{:?}", rotated.body);
    let revoked = l
        .call(
            "POST",
            &format!("/api/agent-instances/{}/status", a.id),
            Auth::Session(OWNER),
            Some(json!({ "status": "revoked" })),
        )
        .await;
    assert_eq!(revoked.status, StatusCode::OK, "{:?}", revoked.body);

    let found = search(&l, "?actions=key.rotated,agent.revoked").await;
    assert_eq!(found["total"], 2);
    for e in found["events"].as_array().unwrap() {
        assert_eq!(e["actor"], format!("user:{OWNER}"));
        assert_eq!(e["agent_did"], a.did);
    }
    let other = l
        .call("GET", "/api/audit/search", Auth::Session(STRANGER), None)
        .await;
    assert_eq!(other.body["total"], 0);
}

#[tokio::test]
async fn the_service_did_comes_from_the_tenants_active_subscription() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let store = l.ctx.agent_identity.as_ref().unwrap();
    for (slug, status) in [("peg", "active"), ("openbao", "revoked")] {
        store
            .create_subscription(&assay_auth::store::Subscription {
                id: format!("sub_{slug}"),
                subscriber_tenant_id: OWNER.to_string(),
                service_tenant_id: "usr_svc".to_string(),
                service_slug: slug.to_string(),
                service_did: format!("did:web:agentid.rs:usr_svc:{slug}"),
                plan: "standard".to_string(),
                limits: json!({}),
                status: status.to_string(),
                billing_ref: None,
                created_at: 1.0,
                updated_at: 1.0,
            })
            .await
            .unwrap();
    }
    let grants = get(&l, OWNER, &format!("/agents/{}/grants", a.id))
        .await
        .body;
    let did = |slug: &str| {
        grants["services"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["slug"] == slug)
            .unwrap()["service_did"]
            .clone()
    };
    assert_eq!(did("peg"), "did:web:agentid.rs:usr_svc:peg");
    assert_eq!(
        did("openbao"),
        Value::Null,
        "a revoked subscription names no service"
    );
    assert_eq!(did("browser-pool"), Value::Null);
}

#[tokio::test]
async fn a_grant_made_through_the_plain_grant_api_reads_like_a_console_grant() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let b = l.agent(OWNER, "bob", 2).await;
    assert_eq!(
        grant(
            &l,
            Auth::Session(OWNER),
            &agent_subject(&b.did),
            &agent_subject(&a.did)
        )
        .await,
        StatusCode::CREATED
    );
    let found = search(&l, "?actions=grant.added").await;
    let doc = &found["events"][0]["event"];
    assert_eq!(doc["before"], Value::Null);
    assert_eq!(doc["grant"]["effect"], "allow");
    assert_eq!(doc["target"]["subject"], a.did);
    assert!(doc["target"].get("relation").is_none());
}

async fn report(l: &Lab, subject: &str, to: Option<&str>) -> lab::Reply {
    l.call(
        "PUT",
        &format!("{BASE}/reports-to"),
        Auth::Session(OWNER),
        Some(json!({ "subject": subject, "reports_to": to })),
    )
    .await
}

async fn manager_of(l: &Lab, subject: &str) -> Option<String> {
    let r = get(l, OWNER, "/reports-to").await.body;
    r["reports_to"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["subject"] == subject)
        .map(|e| e["reports_to"].as_str().unwrap().to_string())
}

async fn add_member(l: &Lab, user: &str, role: &str) {
    l.ctx
        .console
        .as_ref()
        .unwrap()
        .put_member(OWNER, user, role, 1.0)
        .await
        .unwrap();
}

#[tokio::test]
async fn reporting_lines_refuse_loops_and_strangers() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let b = l.agent(OWNER, "bob", 2).await;
    let foreign = l.agent(STRANGER, "eve", 3).await;
    assert_eq!(
        report(&l, &b.did, Some(&a.did)).await.status,
        StatusCode::OK
    );
    assert_eq!(report(&l, &a.did, Some(OWNER)).await.status, StatusCode::OK);
    assert_eq!(
        manager_of(&l, &b.did).await.as_deref(),
        Some(a.did.as_str())
    );

    for (s, m) in [
        (&a.did, &a.did),
        (&a.did, &b.did),
        (&OWNER.to_string(), &b.did),
    ] {
        let r = report(&l, s, Some(m)).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{s} -> {m} closes a loop");
    }
    assert_eq!(
        report(&l, &a.did, Some(&foreign.did)).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        report(&l, &foreign.did, Some(&a.did)).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(manager_of(&l, &a.did).await.as_deref(), Some(OWNER));

    assert_eq!(report(&l, &b.did, None).await.status, StatusCode::OK);
    assert_eq!(manager_of(&l, &b.did).await, None);
    assert_eq!(
        get(&l, STRANGER, "/reports-to").await.body["reports_to"],
        json!([])
    );
}

async fn remove_member(l: &Lab, user: &str) {
    let r = l
        .call(
            "DELETE",
            &format!("/api/members/{user}"),
            Auth::Session(OWNER),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{:?}", r.body);
}

#[tokio::test]
async fn removing_a_member_moves_their_reports_to_their_manager() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let boss = l.agent(OWNER, "boss", 2).await;
    add_member(&l, STRANGER, "member").await;
    report(&l, &a.did, Some(STRANGER)).await;
    report(&l, STRANGER, Some(&boss.did)).await;
    remove_member(&l, STRANGER).await;
    assert_eq!(
        manager_of(&l, &a.did).await.as_deref(),
        Some(boss.did.as_str())
    );
    assert_eq!(
        manager_of(&l, STRANGER).await,
        None,
        "the removed member's own line is gone"
    );
}

#[tokio::test]
async fn without_a_manager_reports_go_to_an_admin_an_agent_may_hold() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let adm = l.agent(OWNER, "admin-bot", 2).await;
    add_member(&l, STRANGER, "member").await;
    let made = l
        .call(
            "PUT",
            &format!("{BASE}/agents/{}/admin", adm.id),
            Auth::Session(OWNER),
            Some(json!({ "admin": true })),
        )
        .await;
    assert_eq!(made.status, StatusCode::NO_CONTENT, "{:?}", made.body);
    report(&l, &a.did, Some(STRANGER)).await;
    remove_member(&l, STRANGER).await;
    assert_eq!(
        manager_of(&l, &a.did).await.as_deref(),
        Some(adm.did.as_str())
    );
}

#[tokio::test]
async fn a_move_up_never_creates_a_loop() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let adm = l.agent(OWNER, "admin-bot", 2).await;
    add_member(&l, STRANGER, "member").await;
    l.call(
        "PUT",
        &format!("{BASE}/agents/{}/admin", adm.id),
        Auth::Session(OWNER),
        Some(json!({ "admin": true })),
    )
    .await;
    report(&l, &adm.did, Some(&a.did)).await;
    report(&l, &a.did, Some(STRANGER)).await;
    remove_member(&l, STRANGER).await;
    assert_eq!(
        manager_of(&l, &a.did).await,
        None,
        "the admin already reports to ada"
    );
}

#[tokio::test]
async fn the_agent_view_names_who_registered_it() {
    let l = console_lab().await;
    let a = l.agent(OWNER, "ada", 1).await;
    let shown = get(&l, OWNER, &format!("/agents/{}", a.id)).await.body;
    assert_eq!(shown["registered_by"], OWNER);
}

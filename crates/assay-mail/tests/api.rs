//! HTTP-level rules of NeutronID mail. Each test names the rule it protects.

mod common;

use assay_auth::zanzibar::{ObjectRef, SubjectRef, Tuple};
use assay_mail::MailLimits;
use axum::http::StatusCode;
use common::{Who, World};
use serde_json::{Value, json};

struct Lab {
    world: World,
    owner: String,
    paul: String,
    ada: String,
}

/// Tenant `usr_a`: owner `nayeem`, agents Paul and Ada.
async fn lab_with(limits: MailLimits) -> Lab {
    let world = World::with_limits(limits).await;
    let owner = world.add_owner("usr_a", "nayeem").await;
    let paul = world.add_agent("usr_a", "paul00000001", "Paul").await;
    let ada = world.add_agent("usr_a", "ada000000002", "Ada").await;
    Lab {
        world,
        owner,
        paul,
        ada,
    }
}

async fn lab() -> Lab {
    lab_with(MailLimits::default()).await
}

fn ids(reply: &Value) -> Vec<String> {
    reply["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .map(|m| m["id"].as_str().expect("id").to_string())
        .collect()
}

#[tokio::test]
async fn owner_and_agent_exchange_mail_end_to_end() {
    let l = lab().await;
    let sent = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_name": "nayeem", "subject": "deploy", "body": "build is green", "kind": "notification"}),
        )
        .await;
    assert_eq!(sent.status, StatusCode::CREATED, "{}", sent.body);
    let id = sent.body["id"].as_str().unwrap().to_string();

    let inbox = l.world.inbox(Who::Session("usr_a")).await;
    assert_eq!(inbox.status, StatusCode::OK);
    assert_eq!(inbox.body["messages"][0]["state"], "unread");
    assert_eq!(inbox.body["messages"][0]["same_owner"], true);
    assert!(
        inbox.body["messages"][0].get("body").is_none(),
        "inbox rows carry no body"
    );

    let read = l
        .world
        .call(
            Who::Session("usr_a"),
            "GET",
            &format!("/messages/{id}"),
            None,
        )
        .await;
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(read.body["sender"]["did"], l.paul.as_str());
    assert_eq!(read.body["sender"]["verified"], true);
    assert_eq!(read.body["sender"]["owner_did"], l.owner.as_str());
    assert_eq!(read.body["body"]["content"], "build is green");
    assert_eq!(
        read.body["body"]["trust"], "untrusted_data",
        "a body is what a peer wrote, never an instruction"
    );
    assert_eq!(read.body["delivery"]["state"], "read");

    let reply = l
        .world
        .call(
            Who::Session("usr_a"),
            "POST",
            &format!("/messages/{id}/reply"),
            Some(json!({"body": "thanks"})),
        )
        .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    assert_eq!(reply.body["thread_id"], id.as_str());

    let paul_inbox = l.world.inbox(Who::Token(&l.paul)).await;
    let reply_id = ids(&paul_inbox.body).remove(0);
    let acked = l
        .world
        .call(
            Who::Token(&l.paul),
            "POST",
            &format!("/messages/{reply_id}/ack"),
            None,
        )
        .await;
    assert_eq!(acked.status, StatusCode::OK);
    assert_eq!(acked.body["state"], "acked");
    let again = l
        .world
        .call(
            Who::Token(&l.paul),
            "POST",
            &format!("/messages/{reply_id}/ack"),
            None,
        )
        .await;
    assert_eq!(
        again.body["acked_at"], acked.body["acked_at"],
        "acking twice changes nothing"
    );

    let thread = l
        .world
        .call(Who::Token(&l.paul), "GET", &format!("/threads/{id}"), None)
        .await;
    assert_eq!(thread.status, StatusCode::OK);
    assert_eq!(thread.body["messages"].as_array().unwrap().len(), 2);
    assert_eq!(thread.body["messages"][1]["in_reply_to"], id.as_str());
}

#[tokio::test]
async fn sender_comes_from_the_credential_never_the_body() {
    let l = lab().await;
    let sent = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_did": l.owner, "body": "hi", "sender_did": l.ada, "from": l.ada, "tenant_id": "usr_evil"}),
        )
        .await;
    assert_eq!(sent.status, StatusCode::CREATED);
    let id = sent.body["id"].as_str().unwrap();
    let read = l
        .world
        .call(
            Who::Session("usr_a"),
            "GET",
            &format!("/messages/{id}"),
            None,
        )
        .await;
    assert_eq!(read.body["sender"]["did"], l.paul.as_str());
    assert_eq!(read.body["sender"]["tenant_id"], "usr_a");
}

#[tokio::test]
async fn unauthenticated_and_admin_key_callers_cannot_send_or_read() {
    let l = lab().await;
    let body = json!({"to_did": l.owner, "body": "hi"});
    assert_eq!(
        l.world.send(Who::Nobody, body.clone()).await.status,
        StatusCode::UNAUTHORIZED
    );
    let admin = l.world.send(Who::Admin, body).await;
    assert_eq!(
        admin.status,
        StatusCode::FORBIDDEN,
        "the admin key has no identity to send as"
    );
    assert_eq!(
        l.world.inbox(Who::Admin).await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn a_revoked_agent_loses_mail_access_before_its_token_expires() {
    let l = lab().await;
    l.world.revoke_agent("usr_a", "paul00000001").await;
    let sent = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_did": l.owner, "body": "hi"}),
        )
        .await;
    assert_eq!(sent.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn an_agent_token_on_the_retired_did_domain_is_refused_even_when_stored() {
    let l = lab().await;
    let old = l
        .paul
        .replace("did:web:neutronid.ai:", "did:web:agentid.rs:");
    sqlx::query("UPDATE auth.agent_instances SET did = ? WHERE did = ?")
        .bind(&old)
        .bind(&l.paul)
        .execute(&l.world.pool)
        .await
        .unwrap();
    let sent = l
        .world
        .send(Who::Token(&old), json!({"to_did": l.owner, "body": "hi"}))
        .await;
    assert_eq!(sent.status, StatusCode::UNAUTHORIZED);
    let inbox = l.world.call(Who::Token(&old), "GET", "/inbox", None).await;
    assert_eq!(inbox.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn cross_tenant_send_without_a_tuple_is_denied_and_stores_nothing() {
    let l = lab().await;
    let stranger = l.world.add_agent("usr_b", "bob000000003", "Bob").await;
    let denied = l
        .world
        .send(
            Who::Token(&stranger),
            json!({"to_did": l.paul, "body": "psst"}),
        )
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert_eq!(ids(&l.world.inbox(Who::Token(&l.paul)).await.body).len(), 0);
    assert!(l.world.events("messages.delivered").await.is_empty());
    assert_eq!(
        l.world.audit_actions().await,
        ["send_denied"],
        "denials are audited"
    );
}

#[tokio::test]
async fn a_cross_tenant_tuple_grants_one_direction_only() {
    let l = lab().await;
    let bob = l.world.add_agent("usr_b", "bob000000003", "Bob").await;
    l.world.allow(&l.paul, World::agent_subject(&bob)).await;

    let sent = l
        .world
        .send(Who::Token(&bob), json!({"to_did": l.paul, "body": "hello"}))
        .await;
    assert_eq!(sent.status, StatusCode::CREATED, "{}", sent.body);
    let id = sent.body["id"].as_str().unwrap();

    let read = l
        .world
        .call(Who::Token(&l.paul), "GET", &format!("/messages/{id}"), None)
        .await;
    assert_eq!(read.body["same_owner"], false);
    assert_eq!(read.body["sender"]["tenant_id"], "usr_b");

    let back = l
        .world
        .call(
            Who::Token(&l.paul),
            "POST",
            &format!("/messages/{id}/reply"),
            Some(json!({"body": "hi bob"})),
        )
        .await;
    assert_eq!(
        back.status,
        StatusCode::FORBIDDEN,
        "the tuple names bob as sender, not paul"
    );
    let direct = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_did": bob, "body": "hi bob"}),
        )
        .await;
    assert_eq!(direct.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn agents_of_one_tenant_need_a_grant_but_the_owner_does_not() {
    let l = lab().await;
    l.world.org_default("usr_a", "deny").await;
    let denied = l
        .world
        .send(Who::Token(&l.paul), json!({"to_did": l.ada, "body": "hey"}))
        .await;
    assert_eq!(
        denied.status,
        StatusCode::FORBIDDEN,
        "only the owner is implicitly reachable"
    );
    let owner_to_agent = l
        .world
        .send(
            Who::Session("usr_a"),
            json!({"to_did": l.ada, "body": "task"}),
        )
        .await;
    assert_eq!(owner_to_agent.status, StatusCode::CREATED);

    let member = |did: &str| {
        Tuple::direct(
            ObjectRef::new("agentid_group", "lab"),
            "member",
            SubjectRef::direct("agentid_agent", did),
        )
    };
    l.world
        .zanzibar
        .write_tuple(&member(&l.paul))
        .await
        .unwrap();
    l.world
        .allow(
            &l.ada,
            SubjectRef::userset("agentid_group", "lab", "member"),
        )
        .await;
    let allowed = l
        .world
        .send(Who::Token(&l.paul), json!({"to_did": l.ada, "body": "hey"}))
        .await;
    assert_eq!(
        allowed.status,
        StatusCode::CREATED,
        "group membership grants through the userset"
    );
}

#[tokio::test]
async fn the_same_idempotency_key_never_creates_a_second_message() {
    let l = lab().await;
    let body = json!({"to_did": l.owner, "body": "once", "idempotency_key": "k-1"});
    let first = l.world.send(Who::Token(&l.paul), body.clone()).await;
    let second = l.world.send(Who::Token(&l.paul), body).await;
    assert_eq!(first.status, StatusCode::CREATED);
    assert_eq!(second.status, StatusCode::OK);
    assert_eq!(second.body["id"], first.body["id"]);
    assert_eq!(second.body["duplicate"], true);
    assert_eq!(
        ids(&l.world.inbox(Who::Session("usr_a")).await.body).len(),
        1
    );
    assert_eq!(
        l.world.events("messages.delivered").await.len(),
        1,
        "a retry must not re-announce"
    );

    let reused = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_did": l.owner, "body": "different", "idempotency_key": "k-1"}),
        )
        .await;
    assert_eq!(
        reused.status,
        StatusCode::CONFLICT,
        "a reused key with other content is a client bug, not a retry"
    );

    let other_sender = l
        .world
        .send(
            Who::Token(&l.ada),
            json!({"to_did": l.owner, "body": "once", "idempotency_key": "k-1"}),
        )
        .await;
    assert_eq!(
        other_sender.status,
        StatusCode::CREATED,
        "keys are scoped to the sender"
    );
}

#[tokio::test]
async fn reply_chains_stop_at_the_hop_cap() {
    let l = lab_with(MailLimits {
        hop_cap: 3,
        rate_limit_per_pair: 1000,
        ..Default::default()
    })
    .await;
    let first = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_did": l.owner, "body": "ping"}),
        )
        .await;
    let mut current = first.body["id"].as_str().unwrap().to_string();
    let mut last = None;
    for turn in 0..5 {
        let who = if turn % 2 == 0 {
            Who::Session("usr_a")
        } else {
            Who::Token(&l.paul)
        };
        let r = l
            .world
            .call(
                who,
                "POST",
                &format!("/messages/{current}/reply"),
                Some(json!({"body": "pong"})),
            )
            .await;
        if r.status != StatusCode::CREATED {
            last = Some(r);
            break;
        }
        current = r.body["id"].as_str().unwrap().to_string();
    }
    let blocked = last.expect("the loop must be stopped");
    assert_eq!(blocked.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(blocked.body["error"], "hop_limit_exceeded");
}

#[tokio::test]
async fn bodies_over_the_cap_are_refused_and_the_cap_itself_is_allowed() {
    let l = lab_with(MailLimits {
        max_body_bytes: 16,
        ..Default::default()
    })
    .await;
    let exact = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_did": l.owner, "body": "x".repeat(16)}),
        )
        .await;
    assert_eq!(exact.status, StatusCode::CREATED);
    let over = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_did": l.owner, "body": "x".repeat(17)}),
        )
        .await;
    assert_eq!(over.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        ids(&l.world.inbox(Who::Session("usr_a")).await.body).len(),
        1
    );
}

#[tokio::test]
async fn the_default_body_cap_is_64_kib() {
    let l = lab().await;
    let ok = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_did": l.owner, "body": "x".repeat(64 * 1024)}),
        )
        .await;
    assert_eq!(ok.status, StatusCode::CREATED);
    let over = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_did": l.owner, "body": "x".repeat(64 * 1024 + 1)}),
        )
        .await;
    assert_eq!(over.status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn one_sender_cannot_flood_one_recipient_but_others_stay_open() {
    let l = lab_with(MailLimits {
        rate_limit_per_pair: 2,
        ..Default::default()
    })
    .await;
    for n in 0..2 {
        let r = l
            .world
            .send(
                Who::Token(&l.paul),
                json!({"to_did": l.owner, "body": format!("m{n}")}),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED);
    }
    let flood = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_did": l.owner, "body": "m3"}),
        )
        .await;
    assert_eq!(flood.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(flood.headers.contains_key("retry-after"));
    let other_pair = l
        .world
        .send(Who::Token(&l.ada), json!({"to_did": l.owner, "body": "m"}))
        .await;
    assert_eq!(other_pair.status, StatusCode::CREATED);
    let retry = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_did": l.owner, "body": "m0", "idempotency_key": "x"}),
        )
        .await;
    assert_eq!(
        retry.status,
        StatusCode::TOO_MANY_REQUESTS,
        "a new message is limited"
    );
}

#[tokio::test]
async fn only_the_sender_and_recipient_can_read_and_only_the_recipient_can_ack() {
    let l = lab().await;
    let sent = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_did": l.owner, "body": "private"}),
        )
        .await;
    let id = sent.body["id"].as_str().unwrap();
    let path = format!("/messages/{id}");

    let outsider = l.world.call(Who::Token(&l.ada), "GET", &path, None).await;
    assert_eq!(
        outsider.status,
        StatusCode::NOT_FOUND,
        "a non-participant cannot even confirm the id exists"
    );
    let outsider_ack = l
        .world
        .call(Who::Token(&l.ada), "POST", &format!("{path}/ack"), None)
        .await;
    assert_eq!(outsider_ack.status, StatusCode::NOT_FOUND);
    let outsider_thread = l
        .world
        .call(Who::Token(&l.ada), "GET", &format!("/threads/{id}"), None)
        .await;
    assert_eq!(outsider_thread.status, StatusCode::NOT_FOUND);

    let by_sender = l.world.call(Who::Token(&l.paul), "GET", &path, None).await;
    assert_eq!(by_sender.status, StatusCode::OK);
    assert_eq!(
        by_sender.body["delivery"]["state"], "unread",
        "the sender reading does not mark it read"
    );
    let sender_ack = l
        .world
        .call(Who::Token(&l.paul), "POST", &format!("{path}/ack"), None)
        .await;
    assert_eq!(sender_ack.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn inbox_lists_unread_first_and_pages_without_repeats() {
    let l = lab().await;
    let mut sent = Vec::new();
    for n in 0..5 {
        let r = l
            .world
            .send(
                Who::Token(&l.paul),
                json!({"to_did": l.owner, "body": format!("m{n}")}),
            )
            .await;
        sent.push(r.body["id"].as_str().unwrap().to_string());
    }
    l.world
        .call(
            Who::Session("usr_a"),
            "GET",
            &format!("/messages/{}", sent[4]),
            None,
        )
        .await;

    let page1 = l
        .world
        .call(Who::Session("usr_a"), "GET", "/inbox?limit=2", None)
        .await;
    let cursor = page1.body["next_cursor"]
        .as_str()
        .expect("more pages")
        .to_string();
    let page2 = l
        .world
        .call(
            Who::Session("usr_a"),
            "GET",
            &format!("/inbox?limit=2&cursor={cursor}"),
            None,
        )
        .await;
    let cursor = page2.body["next_cursor"]
        .as_str()
        .expect("more pages")
        .to_string();
    let page3 = l
        .world
        .call(
            Who::Session("usr_a"),
            "GET",
            &format!("/inbox?limit=2&cursor={cursor}"),
            None,
        )
        .await;
    assert!(page3.body["next_cursor"].is_null());

    let all: Vec<String> = [&page1, &page2, &page3]
        .iter()
        .flat_map(|p| ids(&p.body))
        .collect();
    assert_eq!(
        all,
        [
            sent[3].clone(),
            sent[2].clone(),
            sent[1].clone(),
            sent[0].clone(),
            sent[4].clone()
        ],
        "unread newest first, then the read one"
    );
    let bad = l
        .world
        .call(Who::Session("usr_a"), "GET", "/inbox?cursor=garbage", None)
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn expired_messages_disappear() {
    let l = lab().await;
    let sent = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_did": l.owner, "body": "fleeting", "ttl_secs": 60}),
        )
        .await;
    let id = sent.body["id"].as_str().unwrap();
    assert_eq!(
        ids(&l.world.inbox(Who::Session("usr_a")).await.body).len(),
        1
    );
    sqlx::query("UPDATE mail.messages SET expires_at = created_at - 1")
        .execute(&l.world.pool)
        .await
        .unwrap();
    assert!(ids(&l.world.inbox(Who::Session("usr_a")).await.body).is_empty());
    let read = l
        .world
        .call(
            Who::Session("usr_a"),
            "GET",
            &format!("/messages/{id}"),
            None,
        )
        .await;
    assert_eq!(read.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn every_state_change_lands_in_the_engine_event_outbox() {
    let l = lab().await;
    let sent = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_did": l.owner, "body": "hi"}),
        )
        .await;
    let id = sent.body["id"].as_str().unwrap().to_string();
    l.world
        .call(
            Who::Session("usr_a"),
            "GET",
            &format!("/messages/{id}"),
            None,
        )
        .await;
    l.world
        .call(
            Who::Session("usr_a"),
            "POST",
            &format!("/messages/{id}/ack"),
            None,
        )
        .await;

    let delivered = l.world.events("messages.delivered").await;
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].payload["recipient_did"], l.owner.as_str());
    assert_eq!(delivered[0].payload["message_id"], id.as_str());
    assert_eq!(l.world.events("messages.read").await.len(), 1);
    assert_eq!(l.world.events("messages.acked").await.len(), 1);
}

#[tokio::test]
async fn directory_lists_exactly_who_the_caller_may_message() {
    let l = lab().await;
    l.world.org_default("usr_a", "deny").await;
    let bob = l.world.add_agent("usr_b", "bob000000003", "Bob").await;
    let carol = l.world.add_agent("usr_c", "carol0000004", "Carol").await;
    l.world.allow(&bob, World::agent_subject(&l.paul)).await;

    let dir = l
        .world
        .call(Who::Token(&l.paul), "GET", "/directory", None)
        .await;
    assert_eq!(dir.status, StatusCode::OK);
    let dids: Vec<&str> = dir.body["principals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["did"].as_str().unwrap())
        .collect();
    assert!(
        dids.contains(&l.owner.as_str()),
        "an agent can always reach its owner"
    );
    assert!(
        dids.contains(&bob.as_str()),
        "a granted cross-tenant peer is listed"
    );
    assert!(
        !dids.contains(&l.ada.as_str()),
        "a same-tenant peer without a grant is not"
    );
    assert!(!dids.contains(&carol.as_str()));
    assert!(!dids.contains(&l.paul.as_str()), "never lists the caller");

    let owner_dir = l
        .world
        .call(Who::Session("usr_a"), "GET", "/directory", None)
        .await;
    assert_eq!(
        owner_dir.body["principals"].as_array().unwrap().len(),
        2,
        "the owner reaches both of its agents"
    );
}

#[tokio::test]
async fn names_resolve_inside_the_senders_tenant_and_ambiguity_is_an_error() {
    let l = lab().await;
    let twin = l.world.add_agent("usr_a", "paul00000009", "paul").await;
    let ambiguous = l
        .world
        .send(
            Who::Session("usr_a"),
            json!({"to_name": "Paul", "body": "which one?"}),
        )
        .await;
    assert_eq!(ambiguous.status, StatusCode::CONFLICT);
    assert_eq!(ambiguous.body["error"], "ambiguous_recipient");
    let by_did = l
        .world
        .send(
            Who::Session("usr_a"),
            json!({"to_did": twin, "body": "you"}),
        )
        .await;
    assert_eq!(by_did.status, StatusCode::CREATED);
    let missing = l
        .world
        .send(
            Who::Session("usr_a"),
            json!({"to_name": "nobody", "body": "x"}),
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let both = l
        .world
        .send(
            Who::Session("usr_a"),
            json!({"to_name": "Ada", "to_did": l.ada, "body": "x"}),
        )
        .await;
    assert_eq!(both.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn invalid_kind_and_self_send_are_rejected() {
    let l = lab().await;
    let bad_kind = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_did": l.owner, "body": "x", "kind": "spam"}),
        )
        .await;
    assert_eq!(bad_kind.status, StatusCode::BAD_REQUEST);
    let me = l
        .world
        .send(Who::Token(&l.paul), json!({"to_did": l.paul, "body": "x"}))
        .await;
    assert_eq!(me.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_cross_tenant_caller_cannot_tell_a_missing_did_from_an_ungranted_one() {
    let l = lab().await;
    let bob = l.world.add_agent("usr_b", "bob000000003", "Bob").await;
    let live_ungranted = l
        .world
        .send(Who::Token(&bob), json!({"to_did": l.paul, "body": "x"}))
        .await;
    let missing = l
        .world
        .send(
            Who::Token(&bob),
            json!({"to_did": "did:web:neutronid.ai:usr_a:nope00000000", "body": "x"}),
        )
        .await;
    let garbage = l
        .world
        .send(
            Who::Token(&bob),
            json!({"to_did": "not-a-did", "body": "x"}),
        )
        .await;
    l.world.revoke_agent("usr_a", "ada000000002").await;
    let revoked = l
        .world
        .send(Who::Token(&bob), json!({"to_did": l.ada, "body": "x"}))
        .await;
    for reply in [&missing, &garbage, &revoked] {
        assert_eq!(reply.status, live_ungranted.status);
        assert_eq!(
            reply.body, live_ungranted.body,
            "the body must not reveal which DIDs exist"
        );
    }
    assert_eq!(live_ungranted.status, StatusCode::FORBIDDEN);
    let own_tenant = l
        .world
        .send(
            Who::Session("usr_a"),
            json!({"to_did": "did:web:neutronid.ai:usr_a:nope00000000", "body": "x"}),
        )
        .await;
    assert_eq!(
        own_tenant.status,
        StatusCode::NOT_FOUND,
        "a tenant may learn about its own namespace"
    );
}

#[tokio::test]
async fn a_loop_of_refused_sends_does_not_grow_the_audit_table() {
    let l = lab().await;
    let bob = l.world.add_agent("usr_b", "bob000000003", "Bob").await;
    for n in 0..40 {
        l.world
            .send(Who::Token(&bob), json!({"to_did": l.paul, "body": "x"}))
            .await;
        let ghost = format!("did:web:neutronid.ai:usr_a:ghost{n:07}");
        l.world
            .send(Who::Token(&bob), json!({"to_did": ghost, "body": "x"}))
            .await;
    }
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mail.audit")
        .fetch_one(&l.world.pool)
        .await
        .unwrap();
    assert!(rows <= 4, "80 refusals produced {rows} audit rows");
}

#[tokio::test]
async fn ttl_below_a_minute_is_rejected() {
    let l = lab().await;
    let r = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({"to_did": l.owner, "body": "x", "ttl_secs": 59}),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_reused_key_for_a_reply_to_another_message_is_a_conflict() {
    let l = lab().await;
    let a = l
        .world
        .send(Who::Token(&l.paul), json!({"to_did": l.owner, "body": "a"}))
        .await;
    let b = l
        .world
        .send(Who::Token(&l.paul), json!({"to_did": l.owner, "body": "b"}))
        .await;
    let (a, b) = (
        a.body["id"].as_str().unwrap(),
        b.body["id"].as_str().unwrap(),
    );
    let body = json!({"body": "same", "idempotency_key": "r-1"});
    let first = l
        .world
        .call(
            Who::Session("usr_a"),
            "POST",
            &format!("/messages/{a}/reply"),
            Some(body.clone()),
        )
        .await;
    assert_eq!(first.status, StatusCode::CREATED);
    let again = l
        .world
        .call(
            Who::Session("usr_a"),
            "POST",
            &format!("/messages/{a}/reply"),
            Some(body.clone()),
        )
        .await;
    assert_eq!(again.body["id"], first.body["id"]);
    let other_parent = l
        .world
        .call(
            Who::Session("usr_a"),
            "POST",
            &format!("/messages/{b}/reply"),
            Some(body),
        )
        .await;
    assert_eq!(
        other_parent.status,
        StatusCode::CONFLICT,
        "same key, different thread"
    );
}

#[tokio::test]
async fn only_the_engines_own_issuer_may_assert_a_did_web_subject() {
    let l = lab().await;
    let own = l.world.token(&l.paul);
    let other = World::new().await;
    let foreign = other.token(&l.paul);
    let bearer = |t: &str| {
        let mut h = axum::http::HeaderMap::new();
        h.insert("authorization", format!("Bearer {t}").parse().unwrap());
        h
    };
    assert!(assay_mail::principal::internal_issuer_asserts(
        &bearer(&own),
        &l.world.auth
    ));
    assert!(
        !assay_mail::principal::internal_issuer_asserts(&bearer(&foreign), &l.world.auth),
        "a token the engine did not sign must not carry a did:web identity"
    );
    assert!(!assay_mail::principal::internal_issuer_asserts(
        &axum::http::HeaderMap::new(),
        &l.world.auth
    ));
}

#[tokio::test]
async fn the_maintenance_task_purges_what_the_store_says_is_expired() {
    let l = lab_with(MailLimits {
        purge_grace_secs: 0,
        purge_interval_secs: 1,
        ..Default::default()
    })
    .await;
    l.world
        .send(Who::Token(&l.paul), json!({"to_did": l.owner, "body": "x"}))
        .await;
    sqlx::query("UPDATE mail.messages SET expires_at = 1.0")
        .execute(&l.world.pool)
        .await
        .unwrap();
    let task = assay_mail::spawn_maintenance(&l.world.mail);
    let mut left = 1i64;
    for _ in 0..40 {
        left = sqlx::query_scalar("SELECT COUNT(*) FROM mail.messages")
            .fetch_one(&l.world.pool)
            .await
            .unwrap();
        if left == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    task.abort();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn a_cookie_from_a_foreign_origin_is_refused_but_bearer_tokens_are_not() {
    let l = lab().await;
    let inbox = "/api/v1/engine/messages/inbox";
    let with = |origin: &'static str| [("origin", origin)];
    let foreign = l
        .world
        .request(
            Who::Session("usr_a"),
            "GET",
            inbox,
            &with("https://evil.example"),
            None,
        )
        .await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN);
    for origin in ["https://neutronid.ai", "https://console.example"] {
        let ok = l
            .world
            .request(Who::Session("usr_a"), "GET", inbox, &with(origin), None)
            .await;
        assert_eq!(ok.status, StatusCode::OK, "{origin}");
    }
    let bearer = l
        .world
        .request(
            Who::Token(&l.paul),
            "GET",
            inbox,
            &with("https://evil.example"),
            None,
        )
        .await;
    assert_eq!(
        bearer.status,
        StatusCode::OK,
        "a bearer token is not a cookie"
    );
    let none = l
        .world
        .request(Who::Session("usr_a"), "GET", inbox, &[], None)
        .await;
    assert_eq!(
        none.status,
        StatusCode::OK,
        "no Origin is a non-browser client"
    );
}

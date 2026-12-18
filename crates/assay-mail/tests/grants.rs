//! `message_send` is enforced on every face: REST, MCP and A2A all refuse
//! an ungranted send, store nothing and queue no delivery, and all accept a
//! grant held through a group.

mod common;
#[path = "grants/messaging_policy.rs"]
mod messaging_policy;

use assay_auth::zanzibar::{ObjectRef, SubjectRef, Tuple};
use assay_mail::outbound::{Guard, SecretBox};
use assay_mail::{DeliveryCtx, MailLimits};
use axum::http::StatusCode;
use common::mcp::McpAgent;
use common::{Who, World};
use serde_json::json;

struct Lab {
    world: World,
    sender: McpAgent,
    target: String,
}

/// An MCP-connected sender in `usr_a`; the recipient lives in `usr_b` and
/// has a delivery endpoint, so a leaked send would also leave a job behind.
async fn lab() -> Lab {
    let delivery = DeliveryCtx::new(
        SecretBox::new([3u8; 32]),
        Guard::new(&["http://127.0.0.1:9".to_string()]),
    );
    let world = World::with_delivery(MailLimits::default(), delivery).await;
    world.add_owner("usr_a", "nayeem").await;
    let sender = world.connect_mcp_agent("usr_a", "Sender").await;
    let target = world.add_agent("usr_b", "tgt000000001", "Target").await;
    let ep = world
        .call(
            Who::Token(&target),
            "PUT",
            &format!("/endpoints/{target}"),
            Some(json!({ "kind": "webhook", "url": "http://127.0.0.1:9/hook" })),
        )
        .await;
    assert_eq!(ep.status, StatusCode::CREATED);
    Lab {
        world,
        sender,
        target,
    }
}

async fn counts(w: &World) -> (i64, i64) {
    let messages = sqlx::query_scalar("SELECT COUNT(*) FROM mail.messages")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let jobs = sqlx::query_scalar("SELECT COUNT(*) FROM mail.delivery_jobs")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    (messages, jobs)
}

/// One send on each face; `true` where it was accepted.
async fn send_on_every_face(l: &Lab, tag: &str) -> [bool; 3] {
    let rest = l
        .world
        .send(
            Who::Token(&l.sender.did),
            json!({ "to_did": l.target, "body": format!("rest {tag}") }),
        )
        .await;
    let mcp = l
        .world
        .tool(
            &l.sender.token,
            "send",
            json!({ "to": l.target, "body": format!("mcp {tag}") }),
        )
        .await;
    let a2a = l
        .world
        .a2a_send(
            Who::Token(&l.sender.did),
            &l.target,
            &format!("a2a-{tag}"),
            "a2a",
        )
        .await;
    [
        rest.status == StatusCode::CREATED,
        mcp["isError"] == false,
        a2a.body["result"]["task"].is_object(),
    ]
}

#[tokio::test]
async fn an_ungranted_send_is_refused_on_every_face_and_leaves_nothing() {
    let l = lab().await;
    assert_eq!(send_on_every_face(&l, "denied").await, [false; 3]);
    assert_eq!(counts(&l.world).await, (0, 0));
    let a2a = l
        .world
        .a2a_send(Who::Token(&l.sender.did), &l.target, "again", "x")
        .await;
    assert_eq!(common::a2a::reason(&a2a), "RECIPIENT_NOT_REACHABLE");
    let mcp_over_a2a = l
        .world
        .request(
            Who::Nobody,
            "POST",
            &common::a2a::path_for(&l.target),
            &[
                ("a2a-version", "1.0"),
                ("authorization", &format!("Bearer {}", l.sender.token)),
            ],
            Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "SendMessage",
                         "params": { "message": { "messageId": "o", "role": "ROLE_USER",
                                                  "parts": [{ "text": "x" }] } } })),
        )
        .await;
    assert_eq!(
        common::a2a::reason(&mcp_over_a2a),
        "RECIPIENT_NOT_REACHABLE",
        "an MCP OAuth token on the A2A face is held to the same grant"
    );
}

#[tokio::test]
async fn a_grant_through_a_group_opens_every_face() {
    let l = lab().await;
    l.world
        .allow(
            &l.target,
            SubjectRef::userset("agentid_group", "lab", "member"),
        )
        .await;
    l.world
        .zanzibar
        .write_tuple(&Tuple::direct(
            ObjectRef::new("agentid_group", "lab"),
            "member",
            World::agent_subject(&l.sender.did),
        ))
        .await
        .unwrap();
    assert_eq!(send_on_every_face(&l, "granted").await, [true; 3]);
    assert_eq!(
        counts(&l.world).await,
        (3, 3),
        "each accepted send queues its doorbell"
    );
}

#[tokio::test]
async fn the_mcp_token_needs_the_messages_or_mail_scope() {
    let l = lab().await;
    l.world
        .allow(&l.target, World::agent_subject(&l.sender.did))
        .await;
    for scope in ["messages", "mail"] {
        let token = l.world.mint_mcp_token(&l.sender.did, &[scope]).await;
        let r = l.world.tool(&token, "whoami", json!({})).await;
        assert_eq!(r["isError"], false, "{scope}");
    }
}

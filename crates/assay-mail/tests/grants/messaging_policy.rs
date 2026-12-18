//! An Org's agents message each other by default; the owner can turn the
//! default off or lock an agent or a group in either direction, and a lock
//! beats every grant. Across Orgs only a tuple opens the way. In every case
//! the directory lists exactly the peers a send accepts.

use super::common::{Who, World};
use assay_auth::zanzibar::{NamespaceSchema, ObjectRef, SubjectRef, Tuple};
use axum::http::StatusCode;
use serde_json::json;

const OUT: &str = "messaging_lock_outbound";
const IN: &str = "messaging_lock_inbound";

struct Org {
    world: World,
    owner: String,
    paul: String,
    ada: String,
    bob: String,
}

async fn org() -> Org {
    let world = World::new().await;
    let owner = world.add_owner("usr_a", "nayeem").await;
    let paul = world.add_agent("usr_a", "paul00000001", "Paul").await;
    let ada = world.add_agent("usr_a", "ada000000002", "Ada").await;
    world.add_owner("usr_b", "other").await;
    let bob = world.add_agent("usr_b", "bob000000003", "Bob").await;
    Org {
        world,
        owner,
        paul,
        ada,
        bob,
    }
}

async fn sends(w: &World, from: &str, to: &str) -> bool {
    let r = w
        .send(Who::Token(from), json!({ "to_did": to, "body": "hi" }))
        .await;
    assert!(
        matches!(r.status, StatusCode::CREATED | StatusCode::FORBIDDEN),
        "{from} -> {to}: {:?}",
        r.body
    );
    r.status == StatusCode::CREATED
}

async fn directory(w: &World, who: &str) -> Vec<String> {
    let r = w.call(Who::Token(who), "GET", "/directory", None).await;
    assert_eq!(r.status, StatusCode::OK);
    r.body["principals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["did"].as_str().unwrap().to_string())
        .collect()
}

/// Every peer the directory lists accepts a send and every peer it omits
/// refuses one.
async fn directory_matches_send(o: &Org, caller: &str) {
    let listed = directory(&o.world, caller).await;
    for peer in [&o.owner, &o.paul, &o.ada, &o.bob] {
        if peer == caller {
            continue;
        }
        let accepted = sends(&o.world, caller, peer).await;
        assert_eq!(
            listed.contains(peer),
            accepted,
            "{caller} -> {peer}: listed {listed:?}, send accepted {accepted}"
        );
    }
}

fn agent(did: &str) -> SubjectRef {
    World::agent_subject(did)
}

#[tokio::test]
async fn agents_of_one_org_message_each_other_without_a_grant() {
    let o = org().await;
    assert!(sends(&o.world, &o.paul, &o.ada).await);
    assert!(sends(&o.world, &o.ada, &o.paul).await);
    assert!(directory(&o.world, &o.paul).await.contains(&o.ada));
    directory_matches_send(&o, &o.paul).await;
    directory_matches_send(&o, &o.ada).await;
}

#[tokio::test]
async fn an_org_default_of_deny_closes_agent_to_agent_but_not_the_owner() {
    let o = org().await;
    o.world.org_default("usr_a", "deny").await;
    assert!(!sends(&o.world, &o.paul, &o.ada).await);
    assert!(!directory(&o.world, &o.paul).await.contains(&o.ada));
    assert!(sends(&o.world, &o.paul, &o.owner).await);
    directory_matches_send(&o, &o.paul).await;
    o.world.allow(&o.ada, agent(&o.paul)).await;
    assert!(
        sends(&o.world, &o.paul, &o.ada).await,
        "an explicit grant still opens a pair under deny"
    );
    directory_matches_send(&o, &o.paul).await;
}

#[tokio::test]
async fn an_outbound_lock_stops_the_agent_sending_but_not_receiving() {
    let o = org().await;
    o.world.lock("usr_a", OUT, agent(&o.paul)).await;
    assert!(!sends(&o.world, &o.paul, &o.ada).await);
    assert!(sends(&o.world, &o.ada, &o.paul).await);
    directory_matches_send(&o, &o.paul).await;
    directory_matches_send(&o, &o.ada).await;
}

#[tokio::test]
async fn an_inbound_lock_stops_the_agent_receiving_but_not_sending() {
    let o = org().await;
    o.world.lock("usr_a", IN, agent(&o.ada)).await;
    assert!(!sends(&o.world, &o.paul, &o.ada).await);
    assert!(sends(&o.world, &o.ada, &o.paul).await);
    directory_matches_send(&o, &o.paul).await;
    directory_matches_send(&o, &o.ada).await;
}

#[tokio::test]
async fn a_lock_on_a_group_applies_to_its_members() {
    let o = org().await;
    o.world
        .zanzibar
        .write_tuple(&Tuple::direct(
            ObjectRef::new("agentid_group", "usr_a/ops"),
            "member",
            agent(&o.paul),
        ))
        .await
        .unwrap();
    o.world
        .lock(
            "usr_a",
            OUT,
            SubjectRef::userset("agentid_group", "usr_a/ops", "member"),
        )
        .await;
    assert!(!sends(&o.world, &o.paul, &o.ada).await);
    assert!(
        sends(&o.world, &o.ada, &o.paul).await,
        "ada is not in the group"
    );
    directory_matches_send(&o, &o.paul).await;
}

#[tokio::test]
async fn a_lock_beats_an_explicit_grant() {
    let o = org().await;
    o.world.allow(&o.ada, agent(&o.paul)).await;
    o.world.lock("usr_a", OUT, agent(&o.paul)).await;
    assert!(!sends(&o.world, &o.paul, &o.ada).await);
    directory_matches_send(&o, &o.paul).await;
}

#[tokio::test]
async fn the_owner_and_a_locked_agent_still_reach_each_other() {
    let o = org().await;
    o.world.lock("usr_a", OUT, agent(&o.paul)).await;
    o.world.lock("usr_a", IN, agent(&o.paul)).await;
    assert!(sends(&o.world, &o.paul, &o.owner).await);
    let to_paul = o
        .world
        .send(
            Who::Session("usr_a"),
            json!({ "to_did": o.paul, "body": "task" }),
        )
        .await;
    assert_eq!(to_paul.status, StatusCode::CREATED);
    directory_matches_send(&o, &o.paul).await;
}

#[tokio::test]
async fn across_orgs_only_a_tuple_opens_the_way_and_a_lock_still_wins() {
    let o = org().await;
    assert!(!sends(&o.world, &o.paul, &o.bob).await);
    directory_matches_send(&o, &o.paul).await;
    o.world.allow(&o.bob, agent(&o.paul)).await;
    assert!(sends(&o.world, &o.paul, &o.bob).await);
    assert!(directory(&o.world, &o.paul).await.contains(&o.bob));
    directory_matches_send(&o, &o.paul).await;
    o.world.lock("usr_b", IN, agent(&o.bob)).await;
    assert!(!sends(&o.world, &o.paul, &o.bob).await);
    assert!(
        !directory(&o.world, &o.paul).await.contains(&o.bob),
        "a granted but locked peer is not listed"
    );
    directory_matches_send(&o, &o.paul).await;
}

#[tokio::test]
async fn an_undefined_lock_relation_refuses_agent_to_agent_but_not_the_owner() {
    let o = org().await;
    o.world
        .zanzibar
        .define_namespace(&NamespaceSchema::new("agentid_org"))
        .await
        .unwrap();
    let r = o
        .world
        .send(
            Who::Token(&o.paul),
            json!({ "to_did": o.ada, "body": "hi" }),
        )
        .await;
    assert!(
        !r.status.is_success(),
        "a lock that cannot be evaluated must not read as unlocked: {:?}",
        r.status
    );
    assert!(sends(&o.world, &o.paul, &o.owner).await);
    let to_paul = o
        .world
        .send(
            Who::Session("usr_a"),
            json!({ "to_did": o.paul, "body": "task" }),
        )
        .await;
    assert_eq!(to_paul.status, StatusCode::CREATED);
}

//! The owner console's mail surface: the tenant-wide inbox, per-agent
//! delivery mode (push, wake or pull), per-contact wake and notifications.

mod common;

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;

use assay_mail::outbound::{Guard, Resolve, SecretBox};
use assay_mail::{DeliveryCtx, MailLimits};
use axum::http::StatusCode;
use common::receiver::Receiver;
use common::{Who, World};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

struct NoHosts(HashMap<String, Vec<IpAddr>>);

#[async_trait::async_trait]
impl Resolve for NoHosts {
    async fn resolve(&self, host: &str, _port: u16) -> std::io::Result<Vec<IpAddr>> {
        self.0
            .get(host)
            .cloned()
            .ok_or_else(|| std::io::Error::other("no such host"))
    }
}

struct Lab {
    world: World,
    delivery: DeliveryCtx,
    paul: String,
    ada: String,
    eve: String,
    ada_id: String,
    rx: Receiver,
}

async fn instance_id(world: &World, did: &str) -> String {
    sqlx::query_scalar("SELECT id FROM auth.agent_instances WHERE did = ?")
        .bind(did)
        .fetch_one(&world.pool)
        .await
        .expect("instance id")
}

/// Tenant `usr_a` with agents Paul and Ada, and tenant `usr_b` with Eve. Paul
/// and Eve may message Ada.
async fn lab(max_attempts: i32) -> Lab {
    let rx = Receiver::start().await;
    let mut delivery = DeliveryCtx::new(
        SecretBox::new([9u8; 32]),
        Guard::new(std::slice::from_ref(&rx.origin))
            .with_resolver(Arc::new(NoHosts(HashMap::new()))),
    );
    delivery.retry_delays = Arc::from([0.0].as_slice());
    delivery.max_attempts = max_attempts;
    let world = World::with_delivery(MailLimits::default(), delivery.clone()).await;
    world.add_owner("usr_a", "nayeem").await;
    world.add_owner("usr_b", "eve").await;
    let paul = world.add_agent("usr_a", "paul00000001", "Paul").await;
    let ada = world.add_agent("usr_a", "ada000000002", "Ada").await;
    let eve = world.add_agent("usr_b", "eve000000003", "Eve").await;
    world.allow(&ada, World::agent_subject(&paul)).await;
    world.allow(&ada, World::agent_subject(&eve)).await;
    world.allow(&paul, World::agent_subject(&ada)).await;
    let ada_id = instance_id(&world, &ada).await;
    Lab {
        world,
        delivery,
        paul,
        ada,
        eve,
        ada_id,
        rx,
    }
}

impl Lab {
    async fn owner(&self, method: &str, path: &str, body: Option<Value>) -> common::Reply {
        self.world
            .call(Who::Session("usr_a"), method, path, body)
            .await
    }

    async fn send(&self, from: &str, subject: &str, body: &str) -> String {
        let r = self
            .world
            .send(
                Who::Token(from),
                json!({ "to_did": self.ada, "subject": subject, "body": body }),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
        r.body["id"].as_str().unwrap().to_string()
    }

    async fn drain(&self) -> usize {
        let gate = Arc::new(Semaphore::new(8));
        assay_mail::delivery::run_once(&self.world.mail, &self.delivery, &gate).await
    }

    async fn endpoint(&self) {
        let r = self
            .world
            .call(
                Who::Token(&self.ada),
                "PUT",
                &format!("/endpoints/{}", self.ada),
                Some(json!({ "kind": "webhook", "url": self.rx.url })),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    }

    async fn set_mode(&self, body: Value) -> common::Reply {
        self.owner(
            "PUT",
            &format!("/owner/delivery/{}", self.ada_id),
            Some(body),
        )
        .await
    }

    async fn jobs(&self) -> Vec<(String, String)> {
        sqlx::query_as("SELECT event, state FROM mail.delivery_jobs ORDER BY created_at")
            .fetch_all(&self.world.pool)
            .await
            .unwrap()
    }
}

fn wake_body() -> Value {
    json!({
        "mode": "wake",
        "wake": {
            "command": "claude -p --resume",
            "host": "lab",
            "session": "ada-main",
            "batch_secs": 0,
            "timeout_secs": 600,
        },
    })
}

#[tokio::test]
async fn the_inbox_spans_the_tenant_with_folders_counts_and_filters() {
    let l = lab(12).await;
    let id = l.send(&l.paul, "Status", "how is the sweep going").await;
    l.send(&l.eve, "Intro", "shared scraping queue").await;

    let all = l.owner("GET", "/owner/inbox", None).await;
    assert_eq!(all.status, StatusCode::OK, "{:?}", all.body);
    assert_eq!(all.body["counts"]["all"], 2);
    assert_eq!(all.body["counts"]["unread"], 2);
    assert_eq!(all.body["counts"]["waiting"], 2);
    assert_eq!(all.body["counts"]["cross_tenant"], 1);
    assert_eq!(all.body["counts"]["failed"], 0);
    let first = &all.body["messages"][0];
    assert_eq!(first["subject"], "Intro", "newest first");
    assert_eq!(first["delivery"]["mode"], "pull");
    assert_eq!(first["delivery"]["state"], "waiting");
    assert_eq!(first["sender"]["same_tenant"], false);
    assert_eq!(first["recipient"]["name"], "Ada");
    let ada_row = all.body["recipients"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["did"] == l.ada.as_str())
        .unwrap();
    assert_eq!(ada_row["unread"], 2);
    assert!(
        all.body["recipients"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "human"),
        "the person is a recipient too"
    );

    let cross = l
        .owner("GET", "/owner/inbox?folder=cross_tenant", None)
        .await;
    assert_eq!(cross.body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(cross.body["messages"][0]["subject"], "Intro");
    let found = l.owner("GET", "/owner/inbox?q=SWEEP", None).await;
    assert_eq!(found.body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(found.body["messages"][0]["id"], id.as_str());
    let by_other = l
        .owner("GET", &format!("/owner/inbox?recipient={}", l.paul), None)
        .await;
    assert!(by_other.body["messages"].as_array().unwrap().is_empty());
    let by_mode = l.owner("GET", "/owner/inbox?mode=push", None).await;
    assert!(by_mode.body["messages"].as_array().unwrap().is_empty());
    let bad = l.owner("GET", "/owner/inbox?folder=nope", None).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_pull_message_is_delivered_when_read_and_acked_when_acked() {
    let l = lab(12).await;
    let id = l.send(&l.paul, "Status", "hello").await;
    let read = l
        .world
        .call(Who::Token(&l.ada), "GET", &format!("/messages/{id}"), None)
        .await;
    assert_eq!(read.status, StatusCode::OK);
    let after_read = l.owner("GET", &format!("/owner/messages/{id}"), None).await;
    assert_eq!(after_read.status, StatusCode::OK, "{:?}", after_read.body);
    assert_eq!(after_read.body["delivery"]["state"], "delivered");
    assert_eq!(after_read.body["grant"]["result"], "allow");
    assert_eq!(after_read.body["signature"]["verified"], true);
    assert_eq!(after_read.body["message"]["body"]["content"], "hello");
    let kinds: Vec<&str> = after_read.body["delivery"]["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["store", "read"]);

    let ack = l
        .world
        .call(
            Who::Token(&l.ada),
            "POST",
            &format!("/messages/{id}/ack"),
            Some(json!({})),
        )
        .await;
    assert!(ack.status.is_success(), "{:?}", ack.body);
    let acked = l.owner("GET", &format!("/owner/messages/{id}"), None).await;
    assert_eq!(acked.body["delivery"]["state"], "acked");

    let second = l.send(&l.paul, "Second", "ack me for her").await;
    let by_owner = l
        .owner(
            "POST",
            &format!("/owner/messages/{second}/ack"),
            Some(json!({})),
        )
        .await;
    assert!(by_owner.status.is_success(), "{:?}", by_owner.body);
    let after = l
        .owner("GET", &format!("/owner/messages/{second}"), None)
        .await;
    assert_eq!(after.body["delivery"]["state"], "acked");
    assert_eq!(
        after.body["delivery"]["attempts"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["kind"],
        "ack"
    );
    let refused = l
        .world
        .call(
            Who::Session("usr_b"),
            "POST",
            &format!("/owner/messages/{second}/ack"),
            Some(json!({})),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::NOT_FOUND,
        "another tenant cannot ack it"
    );
    let unread = l.owner("GET", "/owner/inbox?folder=unread", None).await;
    assert!(unread.body["messages"].as_array().unwrap().is_empty());

    let thread = l
        .owner(
            "GET",
            &format!(
                "/owner/threads/{}",
                after_read.body["message"]["thread_id"].as_str().unwrap()
            ),
            None,
        )
        .await;
    assert_eq!(thread.status, StatusCode::OK);
    assert_eq!(thread.body["messages"].as_array().unwrap().len(), 1);

    let outsider = l
        .world
        .call(
            Who::Session("usr_b"),
            "GET",
            &format!("/owner/messages/{id}"),
            None,
        )
        .await;
    assert_eq!(
        outsider.status,
        StatusCode::NOT_FOUND,
        "another tenant's owner cannot see it"
    );
}

#[tokio::test]
async fn a_failing_push_endpoint_shows_as_retrying_then_failed_and_raises_a_notification() {
    let l = lab(2).await;
    l.endpoint().await;
    l.rx.answer(&[502, 502]);
    let id = l.send(&l.paul, "Status", "x").await;
    assert_eq!(l.drain().await, 1);
    let retrying = l.owner("GET", &format!("/owner/messages/{id}"), None).await;
    assert_eq!(retrying.body["delivery"]["mode"], "push");
    assert_eq!(retrying.body["delivery"]["state"], "retrying");
    assert_eq!(l.drain().await, 1);
    let failed = l.owner("GET", "/owner/inbox?folder=failed", None).await;
    assert_eq!(failed.body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(failed.body["messages"][0]["delivery"]["state"], "failed");
    assert_eq!(failed.body["counts"]["failed"], 1);

    let delivery = l.owner("GET", "/owner/delivery", None).await;
    assert_eq!(delivery.status, StatusCode::OK, "{:?}", delivery.body);
    assert_eq!(delivery.body["failures_24h"], 1);
    let ada = delivery.body["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["did"] == l.ada.as_str())
        .unwrap();
    assert_eq!(ada["mode"], "push");
    assert_eq!(ada["failures_24h"], 1);
    assert_eq!(ada["ready"], true);

    let notes = l
        .owner("GET", "/owner/notifications?filter=needs_action", None)
        .await;
    assert_eq!(notes.status, StatusCode::OK, "{:?}", notes.body);
    let note = &notes.body["notifications"][0];
    assert_eq!(note["kind"], "delivery_failed");
    assert_eq!(note["title"], "Delivery failed: Ada");
    assert_eq!(note["needs_action"], true);
}

#[tokio::test]
async fn delivery_modes_validate_and_only_the_tenant_owner_sets_them() {
    let l = lab(12).await;
    let listed = l.owner("GET", "/owner/delivery", None).await;
    assert_eq!(listed.body["counts"]["pull"], 2, "no endpoint means pull");
    assert_eq!(listed.body["counts"]["all"], 2);

    let no_command = l.set_mode(json!({ "mode": "wake" })).await;
    assert_eq!(no_command.status, StatusCode::BAD_REQUEST);
    let bad_mode = l.set_mode(json!({ "mode": "carrier-pigeon" })).await;
    assert_eq!(bad_mode.status, StatusCode::BAD_REQUEST);
    let bad_window = l
        .set_mode(json!({ "mode": "wake", "wake": { "command": "x", "batch_secs": 99999 } }))
        .await;
    assert_eq!(bad_window.status, StatusCode::BAD_REQUEST);
    let push_without_endpoint = l.set_mode(json!({ "mode": "push" })).await;
    assert_eq!(push_without_endpoint.status, StatusCode::CONFLICT);
    assert_eq!(push_without_endpoint.body["error"], "endpoint_required");
    let nothing_to_test = l
        .owner("POST", &format!("/owner/delivery/{}/test", l.ada_id), None)
        .await;
    assert_eq!(nothing_to_test.status, StatusCode::CONFLICT);

    let stranger = l
        .world
        .call(
            Who::Session("usr_b"),
            "PUT",
            &format!("/owner/delivery/{}", l.ada_id),
            Some(wake_body()),
        )
        .await;
    assert_eq!(stranger.status, StatusCode::NOT_FOUND);
    let by_agent = l
        .world
        .call(
            Who::Token(&l.ada),
            "PUT",
            &format!("/owner/delivery/{}", l.ada_id),
            Some(wake_body()),
        )
        .await;
    assert!(
        !by_agent.status.is_success(),
        "an agent cannot set its own mode through the owner route"
    );

    let ok = l.set_mode(wake_body()).await;
    assert_eq!(ok.status, StatusCode::OK, "{:?}", ok.body);
    assert_eq!(ok.body["mode"], "wake");
    let relisted = l.owner("GET", "/owner/delivery", None).await;
    assert_eq!(relisted.body["counts"]["wake"], 1);
    let ada = relisted.body["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["did"] == l.ada.as_str())
        .unwrap();
    assert_eq!(ada["wake"]["command"], "claude -p --resume");
    assert_eq!(ada["ready"], false, "wake needs a runner endpoint");

    let labelled = l
        .set_mode(json!({ "mode": "wake", "label": "Claude runner on lab" }))
        .await;
    assert_eq!(labelled.status, StatusCode::OK, "{:?}", labelled.body);
    let listed = l.owner("GET", "/owner/delivery", None).await;
    let row = listed.body["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["did"] == l.ada.as_str())
        .unwrap();
    assert_eq!(row["label"], "Claude runner on lab");

    let back = l.set_mode(json!({ "mode": "pull" })).await;
    assert_eq!(back.body["wake"]["command"], "claude -p --resume", "kept");
}

#[tokio::test]
async fn wake_rings_the_runner_only_for_senders_allowed_to_wake_the_agent() {
    let l = lab(12).await;
    l.endpoint().await;
    assert_eq!(l.set_mode(wake_body()).await.status, StatusCode::OK);

    let mine = l.send(&l.paul, "Brief", "start").await;
    assert_eq!(
        l.jobs().await,
        [("wake.requested".into(), "pending".into())]
    );
    assert_eq!(l.drain().await, 1);
    let hit = l.rx.hits().pop().expect("the runner was called");
    let event = hit.json();
    assert_eq!(event["type"], "rs.neutronid.wake.requested");
    assert_eq!(event["data"]["messageId"], mine.as_str());
    assert_eq!(event["data"]["wake"]["command"], "claude -p --resume");
    assert_eq!(event["data"]["wake"]["session"], "ada-main");
    assert!(
        !String::from_utf8_lossy(&hit.body).contains("start"),
        "the sender's words stay in the inbox"
    );
    let detail = l
        .owner("GET", &format!("/owner/messages/{mine}"), None)
        .await;
    assert_eq!(detail.body["delivery"]["mode"], "wake");
    assert_eq!(detail.body["delivery"]["state"], "delivered");
    assert_eq!(detail.body["delivery"]["attempts"][0]["kind"], "wake");
    assert_eq!(
        detail.body["delivery"]["attempts"][0]["detail"],
        "Same tenant, wake allowed"
    );

    let waiting = l.send(&l.eve, "Intro", "hello from outside").await;
    assert_eq!(l.jobs().await.len(), 1, "a held message rings nothing");
    let held = l
        .owner("GET", &format!("/owner/messages/{waiting}"), None)
        .await;
    assert_eq!(held.body["delivery"]["held"], true);
    assert_eq!(held.body["delivery"]["state"], "waiting");
    assert_eq!(
        held.body["delivery"]["attempts"][0]["detail"],
        "Other tenant, wake is off for this contact"
    );

    let flag = l
        .owner(
            "PUT",
            &format!("/owner/agents/{}/contacts/{}/wake", l.ada_id, l.eve),
            Some(json!({ "wake": true })),
        )
        .await;
    assert_eq!(flag.status, StatusCode::OK, "{:?}", flag.body);
    l.send(&l.eve, "Again", "still me").await;
    assert_eq!(
        l.jobs().await.len(),
        1,
        "the contact flag alone is not enough while the agent refuses other tenants"
    );
    let open = l
        .set_mode(json!({ "mode": "wake", "wake": { "cross_tenant": true } }))
        .await;
    assert_eq!(open.status, StatusCode::OK);
    l.send(&l.eve, "Third", "now").await;
    assert_eq!(l.jobs().await.len(), 2);

    let off = l
        .owner(
            "PUT",
            &format!("/owner/agents/{}/contacts/{}/wake", l.ada_id, l.paul),
            Some(json!({ "wake": false })),
        )
        .await;
    assert_eq!(off.status, StatusCode::OK);
    l.send(&l.paul, "Quiet", "no ring").await;
    assert_eq!(
        l.jobs().await.len(),
        2,
        "wake off for a same-tenant contact"
    );
}

#[tokio::test]
async fn wakes_inside_the_batch_window_share_one_job_that_waits_for_the_window() {
    let l = lab(12).await;
    l.endpoint().await;
    let mut body = wake_body();
    body["wake"]["batch_secs"] = json!(60);
    assert_eq!(l.set_mode(body).await.status, StatusCode::OK);
    l.send(&l.paul, "One", "a").await;
    l.send(&l.paul, "Two", "b").await;
    l.send(&l.paul, "Three", "c").await;
    assert_eq!(l.jobs().await.len(), 1);
    assert_eq!(l.drain().await, 0, "the window has not closed");
    sqlx::query("UPDATE mail.delivery_jobs SET next_attempt_at = 0")
        .execute(&l.world.pool)
        .await
        .unwrap();
    assert_eq!(l.drain().await, 1);
    assert_eq!(l.rx.hits().len(), 1);
    assert_eq!(l.rx.hits()[0].json()["data"]["unread"], 3);
}

#[tokio::test]
async fn a_pull_agent_is_never_called_even_with_an_endpoint() {
    let l = lab(12).await;
    l.endpoint().await;
    assert_eq!(
        l.set_mode(json!({ "mode": "pull" })).await.status,
        StatusCode::OK
    );
    l.send(&l.paul, "Status", "x").await;
    assert!(l.jobs().await.is_empty());
    assert_eq!(l.drain().await, 0);
}

#[tokio::test]
async fn contacts_list_counterparts_with_wake_flags_and_waiting_counts() {
    let l = lab(12).await;
    l.endpoint().await;
    assert_eq!(l.set_mode(wake_body()).await.status, StatusCode::OK);
    l.send(&l.eve, "Intro", "hi").await;
    l.send(&l.paul, "Brief", "yo").await;
    let r = l
        .owner(
            "PUT",
            &format!("/owner/agents/{}/contacts/{}/wake", l.ada_id, l.eve),
            Some(json!({ "wake": true })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let contacts = l
        .owner("GET", &format!("/owner/agents/{}/contacts", l.ada_id), None)
        .await;
    assert_eq!(contacts.status, StatusCode::OK, "{:?}", contacts.body);
    assert_eq!(contacts.body["agent"]["mode"], "wake");
    assert_eq!(contacts.body["agent"]["cross_tenant_wake"], false);
    let list = contacts.body["contacts"].as_array().unwrap();
    let eve = list.iter().find(|c| c["did"] == l.eve.as_str()).unwrap();
    assert_eq!(eve["same_tenant"], false);
    assert_eq!(eve["waiting"], 1, "held mail waits");
    let paul = list.iter().find(|c| c["did"] == l.paul.as_str()).unwrap();
    assert_eq!(paul["same_tenant"], true);
    assert_eq!(paul["waiting"], 0);
    assert_eq!(contacts.body["wake_flags"][&l.eve], true);

    let bad = l
        .owner(
            "PUT",
            &format!("/owner/agents/{}/contacts/not-a-did/wake", l.ada_id),
            Some(json!({ "wake": true })),
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn notifications_are_derived_and_mark_all_read_clears_the_unread_count() {
    let l = lab(12).await;
    sqlx::query("UPDATE auth.agent_instances SET created_at = ?")
        .bind(assay_mail::ids::now_secs())
        .execute(&l.world.pool)
        .await
        .unwrap();
    l.send(&l.paul, "Status", "x").await;
    let notes = l.owner("GET", "/owner/notifications", None).await;
    assert_eq!(notes.status, StatusCode::OK, "{:?}", notes.body);
    let kinds: Vec<&str> = notes.body["notifications"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"agent_connected"), "{kinds:?}");
    let before = notes.body["counts"]["unread"].as_i64().unwrap();
    assert!(before > 0);

    let read = l.owner("POST", "/owner/notifications/read", None).await;
    assert_eq!(read.status, StatusCode::OK);
    let after = l
        .owner("GET", "/owner/notifications?filter=unread", None)
        .await;
    assert_eq!(after.body["counts"]["unread"], 0);
    assert!(after.body["notifications"].as_array().unwrap().is_empty());
    let all = l.owner("GET", "/owner/notifications", None).await;
    assert_eq!(all.body["counts"]["all"].as_i64().unwrap(), before);

    let bad = l.owner("GET", "/owner/notifications?filter=x", None).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

//! Recipient endpoints, the delivery queue, and the outbound URL guard.

#[path = "../common/mod.rs"]
mod common;
mod modes;

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;

use assay_mail::outbound::sign;
use assay_mail::outbound::{Guard, Resolve, SecretBox};
use assay_mail::{DeliveryCtx, MailLimits};
use axum::http::StatusCode;
use common::receiver::{Hit, Receiver};
use common::{Who, World};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

struct MapResolver(HashMap<String, Vec<IpAddr>>);

#[async_trait::async_trait]
impl Resolve for MapResolver {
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
    rx: Receiver,
}

fn resolver() -> Arc<dyn Resolve> {
    let ip = |s: &str| s.parse::<IpAddr>().unwrap();
    Arc::new(MapResolver(HashMap::from([
        ("internal.example".to_string(), vec![ip("10.0.0.5")]),
        (
            "mixed.example".to_string(),
            vec![ip("93.184.215.14"), ip("127.0.0.1")],
        ),
        ("pinned.test".to_string(), vec![ip("127.0.0.1")]),
    ])))
}

async fn lab_with(max_attempts: i32, extra_allow: &[String]) -> Lab {
    let rx = Receiver::start().await;
    let mut allow = vec![rx.origin.clone()];
    allow.extend_from_slice(extra_allow);
    let mut delivery = DeliveryCtx::new(
        SecretBox::new([9u8; 32]),
        Guard::new(&allow).with_resolver(resolver()),
    );
    delivery.retry_delays = Arc::from([0.0].as_slice());
    delivery.max_attempts = max_attempts;
    let world = World::with_delivery(MailLimits::default(), delivery.clone()).await;
    world.add_owner("usr_a", "nayeem").await;
    let paul = world.add_agent("usr_a", "paul00000001", "Paul").await;
    let ada = world.add_agent("usr_a", "ada000000002", "Ada").await;
    let eve = world.add_agent("usr_b", "eve000000003", "Eve").await;
    world.allow(&ada, World::agent_subject(&paul)).await;
    world.allow(&paul, World::agent_subject(&ada)).await;
    Lab {
        world,
        delivery,
        paul,
        ada,
        eve,
        rx,
    }
}

async fn lab() -> Lab {
    lab_with(12, &[]).await
}

impl Lab {
    async fn register(&self, who: Who<'_>, did: &str, kind: &str, url: &str) -> common::Reply {
        self.world
            .call(
                who,
                "PUT",
                &format!("/endpoints/{did}"),
                Some(json!({ "kind": kind, "url": url })),
            )
            .await
    }

    async fn drain(&self) -> usize {
        let gate = Arc::new(Semaphore::new(8));
        assay_mail::delivery::run_once(&self.world.mail, &self.delivery, &gate).await
    }

    async fn send(&self, body: &str) -> String {
        let r = self
            .world
            .send(
                Who::Token(&self.paul),
                json!({ "to_did": self.ada, "subject": "secret subject", "body": body }),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
        r.body["id"].as_str().unwrap().to_string()
    }

    async fn jobs(&self) -> Vec<(String, i64)> {
        sqlx::query_as("SELECT state, attempts FROM mail.delivery_jobs ORDER BY created_at")
            .fetch_all(&self.world.pool)
            .await
            .unwrap()
    }
}

fn verifies(secret: &str, hit: &Hit) -> bool {
    let ts: i64 = hit.header("webhook-timestamp").parse().unwrap();
    sign::verify(
        secret,
        &hit.header("webhook-id"),
        ts,
        &hit.body,
        &hit.header("webhook-signature"),
    )
}

#[tokio::test]
async fn only_the_principal_or_its_tenant_owner_manages_an_endpoint() {
    let l = lab().await;
    let own = l
        .register(Who::Token(&l.ada), &l.ada, "webhook", &l.rx.url)
        .await;
    assert_eq!(own.status, StatusCode::CREATED);
    let secret = own.body["secret"].as_str().unwrap().to_string();
    assert!(secret.starts_with("whsec_"));

    let read = l
        .world
        .call(
            Who::Token(&l.ada),
            "GET",
            &format!("/endpoints/{}", l.ada),
            None,
        )
        .await;
    assert_eq!(read.body["url"], l.rx.url.as_str());
    assert!(
        read.body.get("secret").is_none(),
        "the secret is shown once"
    );
    assert!(!read.body.to_string().contains(&secret));

    for who in [Who::Token(&l.paul), Who::Token(&l.eve)] {
        let r = l
            .world
            .call(who, "GET", &format!("/endpoints/{}", l.ada), None)
            .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND);
    }
    let stranger = l
        .register(Who::Token(&l.paul), &l.ada, "webhook", &l.rx.url)
        .await;
    assert_eq!(stranger.status, StatusCode::NOT_FOUND);
    let by_owner = l
        .register(Who::Session("usr_a"), &l.ada, "a2a", &l.rx.url)
        .await;
    assert_eq!(by_owner.status, StatusCode::CREATED);
    let foreign_owner = l
        .register(Who::Session("usr_b"), &l.ada, "a2a", &l.rx.url)
        .await;
    assert_eq!(foreign_owner.status, StatusCode::NOT_FOUND);

    let rotated = l
        .world
        .call(
            Who::Token(&l.ada),
            "POST",
            &format!("/endpoints/{}/rotate", l.ada),
            None,
        )
        .await;
    assert_ne!(rotated.body["secret"], by_owner.body["secret"]);
    let gone = l
        .world
        .call(
            Who::Token(&l.ada),
            "DELETE",
            &format!("/endpoints/{}", l.ada),
            None,
        )
        .await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_webhook_recipient_gets_a_signed_doorbell_that_carries_no_content() {
    let l = lab().await;
    let reg = l
        .register(Who::Token(&l.ada), &l.ada, "webhook", &l.rx.url)
        .await;
    let secret = reg.body["secret"].as_str().unwrap().to_string();
    let id = l.send("secret body").await;
    assert_eq!(l.drain().await, 1);

    let hits = l.rx.hits();
    assert_eq!(hits.len(), 1);
    let hit = &hits[0];
    assert_eq!(hit.header("content-type"), "application/cloudevents+json");
    let event = hit.json();
    assert_eq!(event["specversion"], "1.0");
    assert_eq!(event["type"], "rs.neutronid.message.received");
    assert_eq!(event["data"]["messageId"], id.as_str());
    assert_eq!(event["data"]["sender"], l.paul.as_str());
    assert_eq!(
        hit.header("webhook-id"),
        format!("msg_{}", event["id"].as_str().unwrap())
    );
    let raw = String::from_utf8_lossy(&hit.body);
    assert!(!raw.contains("secret body") && !raw.contains("secret subject"));
    assert!(
        verifies(&secret, hit),
        "Standard Webhooks signature must verify"
    );
    assert!(!verifies(&sign::new_secret(), hit));

    let inbox = l.world.inbox(Who::Token(&l.ada)).await;
    assert_eq!(
        inbox.body["messages"][0]["state"], "unread",
        "the doorbell does not read it"
    );
}

#[tokio::test]
async fn retries_keep_the_webhook_id_until_delivered() {
    let l = lab().await;
    l.register(Who::Token(&l.ada), &l.ada, "webhook", &l.rx.url)
        .await;
    l.rx.answer(&[500, 503]);
    l.send("x").await;
    for _ in 0..3 {
        l.drain().await;
    }
    let hits = l.rx.hits();
    assert_eq!(hits.len(), 3);
    let first = hits[0].header("webhook-id");
    assert!(hits.iter().all(|h| h.header("webhook-id") == first));
    assert_eq!(l.jobs().await, [("delivered".to_string(), 3)]);
    assert_eq!(l.drain().await, 0, "a delivered job is never sent again");
}

#[tokio::test]
async fn a_client_error_is_final_and_the_message_stays_in_the_inbox() {
    let l = lab().await;
    l.register(Who::Token(&l.ada), &l.ada, "webhook", &l.rx.url)
        .await;
    l.rx.answer(&[400]);
    l.send("x").await;
    l.drain().await;
    l.drain().await;
    assert_eq!(l.rx.hits().len(), 1);
    assert_eq!(l.jobs().await, [("dead".to_string(), 1)]);
    let ep = l
        .world
        .call(
            Who::Token(&l.ada),
            "GET",
            &format!("/endpoints/{}", l.ada),
            None,
        )
        .await;
    assert_eq!(ep.body["last_error"], "HTTP 400");
    let inbox = l.world.inbox(Who::Token(&l.ada)).await;
    assert_eq!(inbox.body["messages"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_failing_endpoint_goes_dead_after_the_last_attempt() {
    let l = lab_with(4, &[]).await;
    l.register(Who::Token(&l.ada), &l.ada, "webhook", &l.rx.url)
        .await;
    l.rx.answer(&[500; 10]);
    l.send("x").await;
    for _ in 0..6 {
        l.drain().await;
    }
    assert_eq!(l.rx.hits().len(), 4);
    assert_eq!(l.jobs().await, [("dead".to_string(), 4)]);
}

#[tokio::test]
async fn racing_workers_send_a_job_once() {
    let l = lab().await;
    l.register(Who::Token(&l.ada), &l.ada, "webhook", &l.rx.url)
        .await;
    l.send("x").await;
    let (a, b) = tokio::join!(l.drain(), l.drain());
    assert_eq!(a + b, 1);
    assert_eq!(l.rx.hits().len(), 1);
}

#[tokio::test]
async fn an_a2a_endpoint_receives_a_signed_v1_send_message() {
    let l = lab().await;
    let reg = l
        .register(Who::Token(&l.ada), &l.ada, "a2a", &l.rx.url)
        .await;
    let secret = reg.body["secret"].as_str().unwrap().to_string();
    let id = l.send("do the thing").await;
    l.drain().await;
    let hit = &l.rx.hits()[0];
    assert_eq!(hit.header("a2a-version"), "1.0");
    let rpc = hit.json();
    assert_eq!(rpc["method"], "SendMessage");
    let m = &rpc["params"]["message"];
    assert_eq!(m["messageId"], id.as_str());
    assert_eq!(m["taskId"], id.as_str());
    assert_eq!(m["parts"][0]["text"], "do the thing");
    assert_eq!(m["metadata"]["neutronid.ai/sender"]["did"], l.paul.as_str());
    assert_eq!(m["metadata"]["neutronid.ai/sender"]["verified"], true);
    assert_eq!(rpc["params"]["configuration"]["returnImmediately"], true);
    assert!(verifies(&secret, hit));
}

#[tokio::test]
async fn the_guard_refuses_private_and_plain_http_urls_at_registration() {
    let l = lab().await;
    let cases = [
        ("https://127.0.0.1/hook", "url_address_not_allowed"),
        ("https://10.1.2.3/hook", "url_address_not_allowed"),
        (
            "https://169.254.169.254/latest/meta-data",
            "url_address_not_allowed",
        ),
        ("https://[::1]/hook", "url_address_not_allowed"),
        ("https://[::ffff:10.0.0.1]/hook", "url_address_not_allowed"),
        ("https://100.64.0.1/hook", "url_address_not_allowed"),
        ("http://example.com/hook", "url_scheme_not_allowed"),
        ("https://user:pw@example.com/hook", "url_malformed"),
    ];
    for (url, code) in cases {
        let r = l.register(Who::Token(&l.ada), &l.ada, "webhook", url).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{url}");
        assert_eq!(r.body["error"], code, "{url}");
    }
    let port: u16 = l.rx.origin.rsplit(':').next().unwrap().parse().unwrap();
    let neighbour = format!("http://127.0.0.1:{}/hook", port.wrapping_add(1));
    let r = l
        .register(Who::Token(&l.ada), &l.ada, "webhook", &neighbour)
        .await;
    assert_eq!(
        r.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "allowlisting is per origin"
    );
    let ok = l
        .register(Who::Token(&l.ada), &l.ada, "webhook", &l.rx.url)
        .await;
    assert_eq!(ok.status, StatusCode::CREATED);
}

#[tokio::test]
async fn names_that_resolve_to_private_addresses_are_refused_at_delivery() {
    for host in ["internal.example", "mixed.example"] {
        let l = lab().await;
        let r = l
            .register(
                Who::Token(&l.ada),
                &l.ada,
                "webhook",
                &format!("https://{host}/hook"),
            )
            .await;
        assert_eq!(
            r.status,
            StatusCode::CREATED,
            "a name passes the static check"
        );
        l.send("x").await;
        l.drain().await;
        assert_eq!(l.jobs().await, [("dead".to_string(), 1)], "{host}");
        let ep = l
            .world
            .call(
                Who::Token(&l.ada),
                "GET",
                &format!("/endpoints/{}", l.ada),
                None,
            )
            .await;
        assert_eq!(ep.body["last_error"], "url_address_not_allowed", "{host}");
    }
}

#[tokio::test]
async fn redirects_are_never_followed() {
    let target = Receiver::start().await;
    let l = lab_with(12, std::slice::from_ref(&target.origin)).await;
    l.rx.redirect(&target.url);
    l.register(Who::Token(&l.ada), &l.ada, "webhook", &l.rx.url)
        .await;
    l.send("x").await;
    l.drain().await;
    assert_eq!(l.rx.hits().len(), 1);
    assert!(
        target.hits().is_empty(),
        "the redirect target is never called"
    );
    assert_eq!(l.jobs().await, [("dead".to_string(), 1)]);
}

#[tokio::test]
async fn endpoint_test_queues_a_doorbell() {
    let l = lab().await;
    l.register(Who::Token(&l.ada), &l.ada, "webhook", &l.rx.url)
        .await;
    let t = l
        .world
        .call(
            Who::Token(&l.ada),
            "POST",
            &format!("/endpoints/{}/test", l.ada),
            None,
        )
        .await;
    assert_eq!(t.status, StatusCode::ACCEPTED);
    l.drain().await;
    let hit = &l.rx.hits()[0];
    assert_eq!(hit.json()["type"], "rs.neutronid.endpoint.test");
    assert_eq!(
        hit.header("webhook-id"),
        t.body["webhook_id"].as_str().unwrap()
    );
}

#[tokio::test]
async fn the_sender_gets_push_notifications_with_the_reply() {
    let l = lab().await;
    let sent = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "SendMessage",
            json!({
                "message": { "messageId": "p1", "role": "ROLE_USER", "parts": [{ "text": "status?" }] },
                "configuration": {
                    "returnImmediately": true,
                    "taskPushNotificationConfig": {
                        "url": l.rx.url, "token": "tok-1",
                        "authentication": { "scheme": "Bearer", "credentials": "cred-1" },
                    },
                },
            }),
        )
        .await;
    let task_id = sent.body["result"]["task"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    l.world
        .call(
            Who::Token(&l.ada),
            "GET",
            &format!("/messages/{task_id}"),
            None,
        )
        .await;
    l.world
        .call(
            Who::Token(&l.ada),
            "POST",
            &format!("/messages/{task_id}/reply"),
            Some(json!({ "body": "all green" })),
        )
        .await;
    l.world
        .call(
            Who::Token(&l.ada),
            "POST",
            &format!("/messages/{task_id}/ack"),
            None,
        )
        .await;
    l.drain().await;

    let hits = l.rx.hits();
    let last = hits.last().expect("a push arrived");
    assert_eq!(last.header("content-type"), "application/a2a+json");
    assert_eq!(last.header("x-a2a-notification-token"), "tok-1");
    assert_eq!(last.header("authorization"), "Bearer cred-1");
    let update = &last.json()["statusUpdate"];
    assert_eq!(update["taskId"], task_id.as_str());
    assert_eq!(update["status"]["state"], "TASK_STATE_COMPLETED");
    assert_eq!(update["status"]["message"]["parts"][0]["text"], "all green");

    let listed = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "ListTaskPushNotificationConfigs",
            json!({ "taskId": task_id }),
        )
        .await;
    let text = listed.body.to_string();
    assert_eq!(
        listed.body["result"]["configs"].as_array().unwrap().len(),
        1
    );
    assert!(
        !text.contains("tok-1") && !text.contains("cred-1"),
        "secrets are never returned"
    );
}

#[tokio::test]
async fn only_the_sender_registers_push_and_private_urls_are_refused() {
    let l = lab().await;
    let sent = l
        .world
        .a2a_send(Who::Token(&l.paul), &l.ada, "p2", "hi")
        .await;
    let task_id = sent.body["result"]["task"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let config = |url: &str| json!({ "taskId": task_id, "url": url });
    let by_recipient = l
        .world
        .a2a(
            Who::Token(&l.ada),
            &l.paul,
            "CreateTaskPushNotificationConfig",
            config(&l.rx.url),
        )
        .await;
    assert_eq!(common::a2a::code(&by_recipient), -32001);
    let private = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "CreateTaskPushNotificationConfig",
            config("https://169.254.169.254/"),
        )
        .await;
    assert_eq!(common::a2a::code(&private), -32602);
    let created = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "CreateTaskPushNotificationConfig",
            config(&l.rx.url),
        )
        .await;
    let id = created.body["result"]["id"].as_str().unwrap().to_string();
    let got = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "GetTaskPushNotificationConfig",
            json!({ "taskId": task_id, "id": id }),
        )
        .await;
    assert_eq!(got.body["result"]["url"], l.rx.url.as_str());
    let deleted = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "DeleteTaskPushNotificationConfig",
            json!({ "taskId": task_id, "id": id }),
        )
        .await;
    assert_eq!(deleted.body["result"], json!({}));
}

#[tokio::test]
async fn without_a_delivery_key_endpoints_and_push_are_refused() {
    let world = World::with_limits(MailLimits::default()).await;
    let paul = world.add_agent("usr_a", "paul00000001", "Paul").await;
    let ada = world.add_agent("usr_a", "ada000000002", "Ada").await;
    world.allow(&ada, World::agent_subject(&paul)).await;
    let r = world
        .call(
            Who::Token(&ada),
            "PUT",
            &format!("/endpoints/{ada}"),
            Some(json!({ "kind": "webhook", "url": "https://example.com/hook" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    let sent = world.a2a_send(Who::Token(&paul), &ada, "n1", "hi").await;
    let task_id: Value = sent.body["result"]["task"]["id"].clone();
    let push = world
        .a2a(
            Who::Token(&paul),
            &ada,
            "CreateTaskPushNotificationConfig",
            json!({ "taskId": task_id, "url": "https://example.com/hook" }),
        )
        .await;
    assert_eq!(common::a2a::code(&push), -32003);
}

#[tokio::test]
async fn the_request_connects_to_the_address_the_guard_checked() {
    let rx = Receiver::start().await;
    let port = rx.origin.rsplit(':').next().unwrap().to_string();
    let pinned = format!("http://pinned.test:{port}");
    let l = lab_with(12, std::slice::from_ref(&pinned)).await;
    let r = l
        .register(
            Who::Token(&l.ada),
            &l.ada,
            "webhook",
            &format!("{pinned}/hook"),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    l.send("x").await;
    l.drain().await;
    let ep = l
        .world
        .call(
            Who::Token(&l.ada),
            "GET",
            &format!("/endpoints/{}", l.ada),
            None,
        )
        .await;
    assert_eq!(
        rx.hits().len(),
        1,
        "pinned.test exists only in the guard's resolver; reaching it proves the pin: {:?}",
        ep.body
    );
    assert_eq!(l.jobs().await, [("delivered".to_string(), 1)]);
}

#[tokio::test]
async fn an_endpoint_can_carry_the_receivers_own_credential() {
    let l = lab().await;
    let r = l
        .world
        .call(
            Who::Token(&l.ada),
            "PUT",
            &format!("/endpoints/{}", l.ada),
            Some(json!({
                "kind": "webhook",
                "url": l.rx.url,
                "authentication": { "scheme": "Bearer", "credentials": "routine-token" },
            })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(r.body["authentication"], json!({ "scheme": "Bearer" }));
    assert!(!r.body.to_string().contains("routine-token"));
    let read = l
        .world
        .call(
            Who::Token(&l.ada),
            "GET",
            &format!("/endpoints/{}", l.ada),
            None,
        )
        .await;
    assert!(!read.body.to_string().contains("routine-token"));
    l.send("x").await;
    l.drain().await;
    assert_eq!(
        l.rx.hits()[0].header("authorization"),
        "Bearer routine-token"
    );
    let injected = l
        .world
        .call(
            Who::Token(&l.ada),
            "PUT",
            &format!("/endpoints/{}", l.ada),
            Some(json!({
                "kind": "webhook",
                "url": l.rx.url,
                "authentication": { "scheme": "Bearer", "credentials": "a\r\nX-Evil: 1" },
            })),
        )
        .await;
    assert_eq!(injected.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn endpoint_tests_are_throttled_and_never_retried() {
    let l = lab().await;
    l.register(Who::Token(&l.ada), &l.ada, "webhook", &l.rx.url)
        .await;
    let path = format!("/endpoints/{}/test", l.ada);
    let first = l.world.call(Who::Token(&l.ada), "POST", &path, None).await;
    assert_eq!(first.status, StatusCode::ACCEPTED);
    let while_pending = l.world.call(Who::Token(&l.ada), "POST", &path, None).await;
    assert_eq!(while_pending.status, StatusCode::CONFLICT);
    l.rx.answer(&[503]);
    l.drain().await;
    l.drain().await;
    assert_eq!(l.rx.hits().len(), 1, "a failed test is not retried");
    assert_eq!(l.jobs().await, [("dead".to_string(), 1)]);
    let too_soon = l.world.call(Who::Token(&l.ada), "POST", &path, None).await;
    assert_eq!(too_soon.status, StatusCode::TOO_MANY_REQUESTS);
    sqlx::query("UPDATE mail.delivery_jobs SET created_at = created_at - 61")
        .execute(&l.world.pool)
        .await
        .unwrap();
    let later = l.world.call(Who::Token(&l.ada), "POST", &path, None).await;
    assert_eq!(later.status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn one_target_holds_at_most_one_attempt_and_cannot_fill_a_batch() {
    let l = lab().await;
    l.register(Who::Token(&l.ada), &l.ada, "webhook", &l.rx.url)
        .await;
    l.register(Who::Token(&l.paul), &l.paul, "webhook", &l.rx.url)
        .await;
    for i in 0..20 {
        l.send(&format!("to ada {i}")).await;
    }
    l.world
        .send(
            Who::Token(&l.ada),
            json!({ "to_did": l.paul, "body": "to paul" }),
        )
        .await;
    let store = &l.world.mail.store;
    let now = assay_mail::ids::now_secs();
    let claimed = store.claim_due(now, 60.0, 2).await.unwrap();
    let targets: std::collections::HashSet<_> = claimed.iter().map(|j| j.target.clone()).collect();
    assert_eq!(claimed.len(), 2);
    assert_eq!(targets.len(), 2, "the second slot goes to the other target");
    assert!(
        store.claim_due(now, 60.0, 16).await.unwrap().is_empty(),
        "nothing more for a target that already has an attempt in flight"
    );
}

#[tokio::test]
async fn a_full_endpoint_queue_stops_taking_doorbells() {
    let l = lab().await;
    let reg = l
        .register(Who::Token(&l.ada), &l.ada, "webhook", &l.rx.url)
        .await;
    let target = format!("endpoint:{}", reg.body["id"].as_str().unwrap());
    for i in 0..assay_mail::store::MAX_PENDING_PER_TARGET {
        sqlx::query(
            "INSERT INTO mail.delivery_jobs (id, seq, target, event, message_id, state, attempts, \
             next_attempt_at, created_at, updated_at) VALUES (?, 1, ?, 'message.received', ?, \
             'pending', 0, 9e12, 1.0, 1.0)",
        )
        .bind(format!("filler{i}"))
        .bind(&target)
        .bind(format!("m{i}"))
        .execute(&l.world.pool)
        .await
        .unwrap();
    }
    let id = l.send("one too many").await;
    let queued: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM mail.delivery_jobs WHERE message_id = ?")
            .bind(&id)
            .fetch_one(&l.world.pool)
            .await
            .unwrap();
    assert_eq!(queued, 0);
    assert_eq!(
        l.world.inbox(Who::Token(&l.ada)).await.body["unread_count"],
        1,
        "still delivered by pull"
    );
}

#[tokio::test]
async fn a_revoked_recipient_gets_no_further_deliveries() {
    let l = lab().await;
    l.register(Who::Token(&l.ada), &l.ada, "webhook", &l.rx.url)
        .await;
    l.send("x").await;
    l.world.revoke_agent("usr_a", "ada000000002").await;
    l.drain().await;
    assert!(l.rx.hits().is_empty());
    assert_eq!(l.jobs().await, [("dead".to_string(), 1)]);
}

#[tokio::test]
async fn a_push_config_returns_its_signing_secret_once() {
    let l = lab().await;
    let sent = l
        .world
        .a2a_send(Who::Token(&l.paul), &l.ada, "ps1", "hi")
        .await;
    let task_id = sent.body["result"]["task"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let created = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "CreateTaskPushNotificationConfig",
            json!({ "taskId": task_id, "url": l.rx.url }),
        )
        .await;
    let secret = created.body["result"]["webhookSecret"]
        .as_str()
        .unwrap()
        .to_string();
    let id = created.body["result"]["id"].as_str().unwrap().to_string();
    let got = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "GetTaskPushNotificationConfig",
            json!({ "taskId": task_id, "id": id }),
        )
        .await;
    assert!(!got.body.to_string().contains(&secret));
    l.world
        .call(
            Who::Token(&l.ada),
            "GET",
            &format!("/messages/{task_id}"),
            None,
        )
        .await;
    l.drain().await;
    let hit = l.rx.hits().pop().expect("a push");
    assert!(
        verifies(&secret, &hit),
        "the push is signed with the secret shown at creation"
    );
}

#[tokio::test]
async fn a_sealed_secret_moved_to_another_endpoint_does_not_open() {
    let l = lab().await;
    l.register(Who::Token(&l.ada), &l.ada, "webhook", &l.rx.url)
        .await;
    let first: String = sqlx::query_scalar("SELECT secret_enc FROM mail.endpoints")
        .fetch_one(&l.world.pool)
        .await
        .unwrap();
    l.register(Who::Token(&l.ada), &l.ada, "webhook", &l.rx.url)
        .await;
    sqlx::query("UPDATE mail.endpoints SET secret_enc = ?")
        .bind(&first)
        .execute(&l.world.pool)
        .await
        .unwrap();
    l.send("x").await;
    l.drain().await;
    assert!(
        l.rx.hits().is_empty(),
        "the old endpoint's secret is bound to the old endpoint id"
    );
    let error: String = sqlx::query_scalar("SELECT last_error FROM mail.delivery_jobs")
        .fetch_one(&l.world.pool)
        .await
        .unwrap();
    assert_eq!(error, "endpoint secret unreadable");
}

#[tokio::test]
async fn a2a_forwards_carry_the_agentid_message_id_even_for_a2a_senders() {
    let l = lab().await;
    l.register(Who::Token(&l.ada), &l.ada, "a2a", &l.rx.url)
        .await;
    let sent = l
        .world
        .a2a_send(Who::Token(&l.paul), &l.ada, "client-chosen-1", "hi")
        .await;
    let task_id = sent.body["result"]["task"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    l.drain().await;
    let m = &l.rx.hits()[0].json()["params"]["message"];
    assert_eq!(m["messageId"], task_id.as_str());
    assert_ne!(m["messageId"], "client-chosen-1");
}

async fn job(l: &Lab, id: &str, target: &str, attempts: i32, updated: f64, next: f64) {
    sqlx::query(
        "INSERT INTO mail.delivery_jobs (id, seq, target, event, message_id, state, attempts, \
         next_attempt_at, created_at, updated_at) \
         VALUES (?, 1, ?, 'message.received', ?, 'pending', ?, ?, 1.0, ?)",
    )
    .bind(id)
    .bind(target)
    .bind(id)
    .bind(attempts)
    .bind(next)
    .bind(updated)
    .execute(&l.world.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_fresh_target_is_claimed_even_behind_sixteen_slow_ones() {
    let l = lab().await;
    let now = assay_mail::ids::now_secs();
    for t in 0..16 {
        for n in 0..5 {
            job(
                &l,
                &format!("slow{t}-{n}"),
                &format!("endpoint:slow{t}"),
                3,
                now - 1.0,
                now - 1000.0,
            )
            .await;
        }
    }
    job(&l, "fresh-0", "endpoint:fresh", 0, now, now).await;
    let claimed = l.world.mail.store.claim_due(now, 60.0, 16).await.unwrap();
    assert_eq!(claimed.len(), 16);
    assert!(
        claimed.iter().any(|j| j.target == "endpoint:fresh"),
        "a never-tried target goes before targets already tried"
    );
}

#[tokio::test]
async fn a_target_waiting_out_a_retry_is_skipped_entirely() {
    let l = lab().await;
    let now = assay_mail::ids::now_secs();
    job(
        &l,
        "retrying",
        "endpoint:backoff",
        2,
        now - 5.0,
        now + 600.0,
    )
    .await;
    job(&l, "newer", "endpoint:backoff", 0, now - 1.0, now - 1.0).await;
    job(&l, "other", "endpoint:healthy", 0, now - 1.0, now - 1.0).await;
    let claimed = l.world.mail.store.claim_due(now, 60.0, 16).await.unwrap();
    let targets: Vec<_> = claimed.iter().map(|j| j.target.as_str()).collect();
    assert_eq!(targets, ["endpoint:healthy"]);
}

#[tokio::test]
async fn a_suspended_tenant_gets_no_deliveries() {
    use assay_auth::console::tenancy_store::{TENANT_PENDING_DELETION, TenantState};
    let l = lab().await;
    l.register(Who::Token(&l.ada), &l.ada, "webhook", &l.rx.url)
        .await;
    l.send("x").await;
    l.world
        .auth
        .console
        .as_ref()
        .expect("console store")
        .put_tenant_state(&TenantState {
            tenant_id: "usr_a".into(),
            status: TENANT_PENDING_DELETION.into(),
            delete_after: None,
            requested_by: "test".into(),
            updated_at: 1.0,
        })
        .await
        .unwrap();
    l.drain().await;
    assert!(l.rx.hits().is_empty());
    assert_eq!(l.jobs().await, [("dead".to_string(), 1)]);
}

#[tokio::test]
async fn a_failed_attempt_holds_its_target_for_at_most_five_minutes() {
    let l = lab().await;
    let now = assay_mail::ids::now_secs();
    job(
        &l,
        "old-failure",
        "endpoint:stale",
        4,
        now - 600.0,
        now + 3600.0,
    )
    .await;
    job(&l, "waiting", "endpoint:stale", 0, now - 1.0, now - 1.0).await;
    let claimed = l.world.mail.store.claim_due(now, 60.0, 16).await.unwrap();
    let ids: Vec<_> = claimed.iter().map(|j| j.id.as_str()).collect();
    assert_eq!(
        ids,
        ["waiting"],
        "the target is free again; the failed job keeps its own delay"
    );
}

#[tokio::test]
async fn the_claim_index_exists() {
    let l = lab().await;
    let found: Option<String> = sqlx::query_scalar(
        "SELECT name FROM mail.sqlite_master WHERE type = 'index' \
         AND name = 'idx_mail_delivery_jobs_target_updated'",
    )
    .fetch_optional(&l.world.pool)
    .await
    .unwrap();
    assert!(found.is_some());
}

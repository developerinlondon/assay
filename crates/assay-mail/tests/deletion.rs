//! Deleting messages and threads: one side at a time, an agent's own delete
//! is an archive its owner still reads, the purge waits for both sides, and
//! a removed agent's mail data goes with it.

mod common;

use axum::http::StatusCode;
use common::{Who, World};
use serde_json::{Value, json};

struct Lab {
    world: World,
    paul: String,
    ada: String,
    ada_id: String,
    id: String,
    thread: String,
}

/// Tenant `usr_a` with Paul and Ada; Paul sent Ada one message with an
/// idempotency key. Tenant `usr_b` with its own owner. Admin deletes are
/// purged after a minute, so the 7-day floor for an agent's own shows.
async fn lab() -> Lab {
    let world = World::with_limits(assay_mail::MailLimits {
        purge_grace_secs: 60,
        ..Default::default()
    })
    .await;
    world.add_owner("usr_a", "nayeem").await;
    world.add_owner("usr_b", "eve").await;
    let paul = world.add_agent("usr_a", "paul00000001", "Paul").await;
    let ada = world.add_agent("usr_a", "ada000000002", "Ada").await;
    world.allow(&ada, World::agent_subject(&paul)).await;
    let sent = world
        .send(
            Who::Token(&paul),
            json!({ "to_did": ada, "subject": "secret", "body": "the plan", "idempotency_key": "k1" }),
        )
        .await;
    assert_eq!(sent.status, StatusCode::CREATED, "{:?}", sent.body);
    let ada_id: String = sqlx::query_scalar("SELECT id FROM auth.agent_instances WHERE did = ?")
        .bind(&ada)
        .fetch_one(&world.pool)
        .await
        .unwrap();
    Lab {
        id: sent.body["id"].as_str().unwrap().to_string(),
        thread: sent.body["thread_id"].as_str().unwrap().to_string(),
        world,
        paul,
        ada,
        ada_id,
    }
}

impl Lab {
    async fn delete(&self, who: Who<'_>, path: &str) -> StatusCode {
        self.world.call(who, "DELETE", path, None).await.status
    }

    async fn inbox_ids(&self, who: Who<'_>, path: &str) -> Vec<String> {
        let r = self.world.call(who, "GET", path, None).await;
        assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
        r.body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_string())
            .collect()
    }

    async fn owner_inbox(&self) -> Vec<String> {
        self.inbox_ids(
            Who::Session("usr_a"),
            &format!("/owner/agents/{}/inbox", self.ada_id),
        )
        .await
    }

    async fn purge(&self, at: f64) -> u64 {
        let limits = &self.world.mail.limits;
        self.world
            .mail
            .store
            .purge(at, limits.purge_grace_secs, limits.audit_retention_secs)
            .await
            .unwrap()
            .deleted
    }

    async fn content(&self) -> (String, Option<f64>, i64) {
        let (body, purged): (String, Option<f64>) =
            sqlx::query_as("SELECT body, purged_at FROM mail.messages WHERE id = ?")
                .bind(&self.id)
                .fetch_one(&self.world.pool)
                .await
                .unwrap();
        let parts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mail.parts WHERE message_id = ?")
            .bind(&self.id)
            .fetch_one(&self.world.pool)
            .await
            .unwrap();
        (body, purged, parts)
    }
}

fn now() -> f64 {
    assay_mail::ids::now_secs()
}

#[tokio::test]
async fn an_agents_delete_hides_its_side_only_and_the_owner_still_sees_it_archived() {
    let l = lab().await;
    let path = format!("/messages/{}", l.id);
    assert_eq!(
        l.delete(Who::Token(&l.ada), &path).await,
        StatusCode::NO_CONTENT
    );
    assert!(l.inbox_ids(Who::Token(&l.ada), "/inbox").await.is_empty());
    assert_eq!(
        l.world
            .call(Who::Token(&l.ada), "GET", &path, None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        l.world
            .call(Who::Token(&l.paul), "GET", &path, None)
            .await
            .status,
        StatusCode::OK,
        "the sender's copy is untouched"
    );
    assert_eq!(
        l.owner_inbox().await,
        vec![l.id.clone()],
        "an agent's own delete is an archive"
    );
    assert_eq!(
        l.delete(Who::Token(&l.ada), &path).await,
        StatusCode::NOT_FOUND,
        "already gone for her"
    );
    assert_eq!(
        l.purge(now() + 30.0 * 86_400.0).await,
        0,
        "one side is not enough"
    );
    assert_eq!(l.content().await.0, "the plan");
}

#[tokio::test]
async fn an_admin_names_the_mailbox_and_never_reaches_another_tenants() {
    let l = lab().await;
    let mine = format!("/messages/{}?mailbox={}", l.id, l.ada);
    assert_eq!(
        l.delete(Who::Session("usr_b"), &mine).await,
        StatusCode::NOT_FOUND,
        "not yours"
    );
    assert_eq!(l.delete(Who::Admin, &mine).await, StatusCode::FORBIDDEN);
    assert_eq!(
        l.delete(Who::Session("usr_a"), &mine).await,
        StatusCode::NO_CONTENT
    );
    assert!(
        l.owner_inbox().await.is_empty(),
        "an admin delete hides it from the owner too"
    );
    assert!(l.inbox_ids(Who::Token(&l.ada), "/inbox").await.is_empty());
    let thread = l
        .world
        .call(
            Who::Token(&l.paul),
            "GET",
            &format!("/threads/{}", l.thread),
            None,
        )
        .await;
    assert_eq!(
        thread.status,
        StatusCode::OK,
        "Paul's side of the thread stays"
    );
}

#[tokio::test]
async fn the_purge_waits_for_both_sides_and_keeps_a_stub_that_blocks_replay() {
    let l = lab().await;
    assert_eq!(
        l.delete(Who::Token(&l.paul), &format!("/threads/{}", l.thread))
            .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        l.delete(
            Who::Session("usr_a"),
            &format!("/messages/{}?mailbox={}", l.id, l.ada)
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let grace = l.world.mail.limits.purge_grace_secs as f64;
    assert_eq!(
        l.purge(now() + grace + 60.0).await,
        0,
        "Paul's own delete waits out the 7-day floor"
    );
    assert_eq!(l.purge(now() + 8.0 * 86_400.0 + grace).await, 1);
    let (body, purged, parts) = l.content().await;
    assert_eq!((body.as_str(), parts), ("", 0));
    assert!(purged.is_some());
    assert!(
        l.owner_inbox().await.is_empty(),
        "a purged stub is shown to no one"
    );
    let again = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({ "to_did": l.ada, "subject": "secret", "body": "again", "idempotency_key": "k1" }),
        )
        .await;
    assert_ne!(
        again.status,
        StatusCode::CREATED,
        "a purged key is not accepted again: {:?}",
        again.body
    );
    assert!(l.inbox_ids(Who::Token(&l.ada), "/inbox").await.is_empty());
}

#[tokio::test]
async fn a_removed_agent_loses_its_endpoint_and_its_side_of_every_message() {
    let l = lab().await;
    for (id, did, target) in [
        ("ep_ada", &l.ada, "endpoint:ep_ada"),
        ("ep_paul", &l.paul, "endpoint:ep_paul"),
    ] {
        sqlx::query(
            "INSERT INTO mail.endpoints (id, did, tenant_id, kind, url, secret_enc, created_by, created_at, updated_at)
             VALUES (?, ?, 'usr_a', 'webhook', 'https://hooks.example/', 'x', 'usr_a', 0, 0)",
        )
        .bind(id)
        .bind(did)
        .execute(&l.world.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO mail.delivery_jobs (id, target, event, message_id, state, next_attempt_at, created_at, updated_at)
             VALUES (?, ?, 'message.created', ?, 'pending', 0, 0, 0)",
        )
        .bind(format!("job_{id}"))
        .bind(target)
        .bind(&l.id)
        .execute(&l.world.pool)
        .await
        .unwrap();
    }
    let count = |sql: &'static str| {
        let pool = l.world.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sql)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    l.world
        .auth
        .data_hooks
        .agent_removed("usr_a", &l.ada)
        .await
        .unwrap();
    assert_eq!(
        count("SELECT COUNT(*) FROM mail.endpoints").await,
        1,
        "only Paul's endpoint is left"
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM mail.delivery_jobs").await,
        1,
        "Ada's queued delivery is gone"
    );
    assert!(l.owner_inbox().await.is_empty());
    let paul_view: Value = l
        .world
        .call(
            Who::Token(&l.paul),
            "GET",
            &format!("/messages/{}", l.id),
            None,
        )
        .await
        .body;
    assert_eq!(
        paul_view["id"],
        l.id.as_str(),
        "the other party keeps its copy"
    );
    assert_eq!(
        l.delete(Who::Token(&l.paul), &format!("/messages/{}", l.id))
            .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        l.purge(now() + 9.0 * 86_400.0).await,
        1,
        "both sides gone: purged"
    );
}

#[tokio::test]
async fn a_persons_photo_shows_in_the_directory() {
    let l = lab().await;
    l.world
        .auth
        .console
        .as_ref()
        .unwrap()
        .set_user_photo("usr_a", Some(("image/png", b"\x89PNG\r\n\x1a\n")), 1.0)
        .await
        .unwrap();
    let dir = l
        .world
        .call(Who::Token(&l.paul), "GET", "/directory", None)
        .await;
    assert_eq!(dir.status, StatusCode::OK, "{:?}", dir.body);
    let entries = dir.body["principals"]
        .as_array()
        .or(dir.body["entries"].as_array())
        .cloned()
        .unwrap_or_default();
    let human = entries
        .iter()
        .find(|e| e["kind"] == "human")
        .unwrap_or_else(|| panic!("{:?}", dir.body));
    assert!(
        human["photo"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
    assert!(
        entries
            .iter()
            .filter(|e| e["kind"] == "agent")
            .all(|e| e.get("photo").is_none())
    );
}

#[tokio::test]
async fn a_purged_account_loses_its_side_of_every_message_it_sent_as_a_person() {
    let l = lab().await;
    l.world
        .allow(
            &l.ada,
            assay_auth::zanzibar::SubjectRef::direct("user", "usr_b"),
        )
        .await;
    let eve = "did:web:neutronid.ai:usr_b:eve";
    let sent = l
        .world
        .send(
            Who::Session("usr_b"),
            json!({ "to_did": l.ada, "body": "from a person" }),
        )
        .await;
    assert_eq!(sent.status, StatusCode::CREATED, "{:?}", sent.body);
    let id = sent.body["id"].as_str().unwrap().to_string();
    l.world
        .auth
        .data_hooks
        .account_purged("usr_b", eve)
        .await
        .unwrap();
    let by: Option<String> =
        sqlx::query_scalar("SELECT sender_deleted_by FROM mail.messages WHERE id = ?")
            .bind(&id)
            .fetch_one(&l.world.pool)
            .await
            .unwrap();
    assert_eq!(by.as_deref(), Some("admin"));
    assert!(
        l.inbox_ids(Who::Token(&l.ada), "/inbox")
            .await
            .contains(&id),
        "the recipient keeps its copy"
    );
    assert_eq!(l.purge(now() + 120.0).await, 0, "one side still holds it");
}

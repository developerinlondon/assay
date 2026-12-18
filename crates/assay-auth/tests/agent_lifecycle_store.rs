//! The store's own guards on key changes, without the HTTP handlers in
//! front: a race or a handler bug must still not revoke the wrong key,
//! reuse a code, or cross agents. Runs on SQLite always and on Postgres
//! when `TEST_DATABASE_URL` names a server.

mod common;

use assay_auth::store::lifecycle::{
    AgentEvent, EventQuery, KEY_ACTIVE, KeyChange, KeyChangeOutcome, ProfileUpdate, ReenrolCode,
    RevokeKeys,
};
use assay_auth::store::{AgentIdentityStore, AgentInstance, AgentKey, Blueprint, User, UserStore};
use serde_json::json;

const TENANT: &str = "usr_store01";

fn instance(id: &str, slug: &str) -> AgentInstance {
    AgentInstance {
        id: id.to_string(),
        blueprint_id: "bpt_store".to_string(),
        tenant_id: TENANT.to_string(),
        slug: slug.to_string(),
        display_name: slug.to_string(),
        did: format!("did:web:agentid.rs:{TENANT}:{slug}"),
        public_key: format!("pk-{id}"),
        status: "active".to_string(),
        card_signature: None,
        card_statement: None,
        custody: "client".to_string(),
        created_at: 1.0,
    }
}

fn key(instance_id: &str, key_id: &str) -> AgentKey {
    AgentKey {
        instance_id: instance_id.to_string(),
        key_id: key_id.to_string(),
        tenant_id: TENANT.to_string(),
        public_key: format!("pk-{instance_id}-{key_id}"),
        runtime: None,
        status: KEY_ACTIVE.to_string(),
        created_at: 10.0,
        revoked_at: None,
    }
}

fn change(instance_id: &str, revoke: RevokeKeys, new_key_id: &str) -> KeyChange {
    KeyChange {
        tenant_id: TENANT.to_string(),
        instance_id: instance_id.to_string(),
        revoke,
        new_key: key(instance_id, new_key_id),
        consume_code: None,
        max_active: 4,
        now: 20.0,
    }
}

fn code(hash: &str, instance_id: &str, expires_at: f64) -> ReenrolCode {
    ReenrolCode {
        code_hash: hash.to_string(),
        instance_id: instance_id.to_string(),
        tenant_id: TENANT.to_string(),
        runtime: None,
        keep_existing_keys: false,
        created_at: 5.0,
        expires_at,
        used_at: None,
    }
}

async fn seed(users: &dyn UserStore, store: &dyn AgentIdentityStore) {
    users
        .create_user(&User {
            id: TENANT.to_string(),
            email: None,
            email_verified: false,
            display_name: None,
            created_at: 0.0,
            did_slug: None,
        })
        .await
        .unwrap();
    store
        .create_blueprint(&Blueprint {
            id: "bpt_store".to_string(),
            tenant_id: TENANT.to_string(),
            display_name: "bp".to_string(),
            harness: "claude-code".to_string(),
            default_skills: vec![],
            transport: "mcp".to_string(),
            grants: vec![],
            policy: json!({}),
            skills_manifest: vec![],
            created_at: 0.0,
            updated_at: 0.0,
        })
        .await
        .unwrap();
    for (id, slug) in [
        ("inst_a", "aaaaaaaaaaaa"),
        ("inst_b", "bbbbbbbbbbbb"),
        ("inst_c", "cccccccccccc"),
        ("inst_s", "ssssssssssss"),
    ] {
        store.create_instance(&instance(id, slug)).await.unwrap();
    }
}

async fn guards_hold(store: &dyn AgentIdentityStore) {
    let keys = store.list_keys("inst_a").await.unwrap();
    assert_eq!(keys.len(), 1, "create_instance writes the first key");
    assert_eq!(keys[0].key_id, "key-1");

    let apply = |c: KeyChange| async move { store.apply_key_change(&c).await.unwrap() };
    assert_eq!(
        apply(change("inst_a", RevokeKeys::One("key-1".into()), "key-2")).await,
        KeyChangeOutcome::Applied
    );
    // key-1 is revoked now: a second rotation from it changes nothing.
    assert_eq!(
        apply(change("inst_a", RevokeKeys::One("key-1".into()), "key-3")).await,
        KeyChangeOutcome::KeyNotActive
    );
    // Another agent's key id is not this agent's key.
    assert_eq!(
        apply(change("inst_b", RevokeKeys::One("key-2".into()), "key-9")).await,
        KeyChangeOutcome::KeyNotActive
    );
    let a = store.get_instance(TENANT, "inst_a").await.unwrap().unwrap();
    assert_eq!(
        a.public_key, "pk-inst_a-key-2",
        "mirror follows the newest key"
    );

    store
        .create_reenrol_code(&code("h_a", "inst_a", 1e12))
        .await
        .unwrap();
    let mut with_code = change("inst_b", RevokeKeys::AllActive, "key-x");
    with_code.consume_code = Some(("h_a".into(), 30.0));
    assert_eq!(
        apply(with_code.clone()).await,
        KeyChangeOutcome::CodeRejected,
        "A's code cannot enrol a key on B"
    );
    let mut own = change("inst_a", RevokeKeys::AllActive, "key-4");
    own.consume_code = Some(("h_a".into(), 30.0));
    assert_eq!(apply(own.clone()).await, KeyChangeOutcome::Applied);
    own.new_key.key_id = "key-5".into();
    assert_eq!(
        apply(own).await,
        KeyChangeOutcome::CodeRejected,
        "single use"
    );

    store
        .create_reenrol_code(&code("h_old", "inst_b", 25.0))
        .await
        .unwrap();
    let mut late = change("inst_b", RevokeKeys::AllActive, "key-y");
    late.consume_code = Some(("h_old".into(), 30.0));
    assert_eq!(apply(late).await, KeyChangeOutcome::CodeRejected, "expired");

    let mut crowded = change("inst_b", RevokeKeys::None, "key-z");
    crowded.max_active = 1;
    assert_eq!(apply(crowded).await, KeyChangeOutcome::TooManyKeys);

    let mut foreign = change("inst_b", RevokeKeys::None, "key-w");
    foreign.tenant_id = "usr_someone_else".into();
    assert_eq!(apply(foreign).await, KeyChangeOutcome::InstanceNotActive);

    assert!(
        !store
            .revoke_key("usr_someone_else", "inst_a", "key-4", 40.0)
            .await
            .unwrap()
    );
    assert!(
        store
            .revoke_key(TENANT, "inst_a", "key-4", 40.0)
            .await
            .unwrap()
    );
    assert!(
        !store
            .revoke_key(TENANT, "inst_a", "key-4", 41.0)
            .await
            .unwrap()
    );

    store
        .update_instance(TENANT, "inst_b", None, Some("revoked"))
        .await
        .unwrap();
    assert_eq!(
        apply(change("inst_b", RevokeKeys::AllActive, "key-v")).await,
        KeyChangeOutcome::InstanceNotActive
    );
}

fn transfer_event(tenant: &str, instance_id: &str) -> AgentEvent {
    AgentEvent {
        id: format!("evt_{instance_id}_{tenant}"),
        tenant_id: tenant.to_string(),
        instance_id: instance_id.to_string(),
        did: format!("did:web:agentid.rs:{TENANT}:{instance_id}"),
        event: "custody.transferred".to_string(),
        actor: tenant.to_string(),
        detail: json!({ "old_custody": "client", "new_custody": "engine", "client_id": "dcr_x" }),
        created_at: 50.0,
    }
}

/// A custody transfer is all-or-nothing and only for the owner's own,
/// active, non-service, client-custodied agent.
async fn custody_transfer_holds(store: &dyn AgentIdentityStore) {
    store
        .create_reenrol_code(&code("h-c", "inst_c", 1e12))
        .await
        .unwrap();
    assert!(
        !store
            .transfer_to_engine_custody(&transfer_event("usr_other", "inst_c"))
            .await
            .unwrap(),
        "another tenant cannot move the agent"
    );
    store
        .patch_profile(
            "inst_s",
            TENANT,
            &ProfileUpdate {
                kind: Some("service".to_string()),
                ..Default::default()
            },
            1.0,
        )
        .await
        .unwrap();
    assert!(
        !store
            .transfer_to_engine_custody(&transfer_event(TENANT, "inst_s"))
            .await
            .unwrap(),
        "a service is never moved"
    );
    for id in ["inst_c", "inst_s"] {
        let inst = store.get_instance(TENANT, id).await.unwrap().unwrap();
        assert_eq!(inst.custody, "client", "{id} unchanged");
        assert!(
            store
                .list_keys(id)
                .await
                .unwrap()
                .iter()
                .any(|k| k.is_active())
        );
        let events = store
            .list_events(
                TENANT,
                id,
                &EventQuery {
                    limit: 10,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(events.is_empty(), "a refused transfer records nothing");
    }

    let moved = transfer_event(TENANT, "inst_c");
    assert!(store.transfer_to_engine_custody(&moved).await.unwrap());
    let inst = store.get_instance(TENANT, "inst_c").await.unwrap().unwrap();
    assert_eq!(inst.custody, "engine");
    assert_eq!(inst.did, "did:web:agentid.rs:usr_store01:cccccccccccc");
    assert!(
        store
            .list_keys("inst_c")
            .await
            .unwrap()
            .iter()
            .all(|k| !k.is_active())
    );
    assert!(
        store
            .get_reenrol_code("h-c")
            .await
            .unwrap()
            .unwrap()
            .used_at
            .is_some(),
        "an outstanding re-enrol code cannot bring a client key back"
    );
    let events = store
        .list_events(
            TENANT,
            "inst_c",
            &EventQuery {
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(events, vec![moved.clone()]);
    assert!(
        !store
            .transfer_to_engine_custody(&transfer_event(TENANT, "inst_c"))
            .await
            .unwrap(),
        "already engine-custodied"
    );
    assert_eq!(
        store
            .apply_key_change(&change("inst_c", RevokeKeys::None, "key-back"))
            .await
            .unwrap(),
        KeyChangeOutcome::EngineCustody,
        "no client key can be added to an engine-custodied agent"
    );
    assert!(
        !store
            .update_instance(TENANT, "inst_c", Some("pk-owner-late"), None)
            .await
            .unwrap(),
        "an owner key set racing the transfer finds no client-custodied row"
    );
    assert!(
        store
            .list_keys("inst_c")
            .await
            .unwrap()
            .iter()
            .all(|k| !k.is_active())
    );
}

#[cfg(feature = "backend-sqlite")]
#[tokio::test]
async fn store_guards_hold_sqlite() {
    let pool = common::setup_sqlite().await;
    let users = assay_auth::store::SqliteUserStore::new(pool.clone());
    let store = assay_auth::store::SqliteAgentIdentityStore::new(pool);
    seed(&users, &store).await;
    guards_hold(&store).await;
    custody_transfer_holds(&store).await;
}

#[cfg(feature = "backend-postgres")]
#[tokio::test]
async fn store_guards_hold_pg() {
    use sqlx::PgPool;
    let Ok(admin_url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("TEST_DATABASE_URL unset; skipping store_guards_hold_pg");
        return;
    };
    let name = format!(
        "assay_test_lifecycle_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let admin = PgPool::connect(&admin_url).await.expect("admin connect");
    sqlx::query(&format!("DROP DATABASE IF EXISTS {name}"))
        .execute(&admin)
        .await
        .unwrap();
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&admin)
        .await
        .unwrap();
    let mut url = url::Url::parse(&admin_url).unwrap();
    url.set_path(&format!("/{name}"));
    let pool = PgPool::connect(url.as_str())
        .await
        .expect("connect test db");
    sqlx::query("CREATE SCHEMA IF NOT EXISTS engine")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS engine.migrations (
            module TEXT NOT NULL, version INTEGER NOT NULL, PRIMARY KEY (module, version))",
    )
    .execute(&pool)
    .await
    .unwrap();
    assay_auth::schema::migrate_postgres(&pool)
        .await
        .expect("migrate");
    let users = assay_auth::store::PostgresUserStore::new(pool.clone());
    let store = assay_auth::store::PostgresAgentIdentityStore::new(pool.clone());
    seed(&users, &store).await;
    guards_hold(&store).await;
    custody_transfer_holds(&store).await;
    pool.close().await;
    sqlx::query(&format!("DROP DATABASE IF EXISTS {name}"))
        .execute(&admin)
        .await
        .unwrap();
}

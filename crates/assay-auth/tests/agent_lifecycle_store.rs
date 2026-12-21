//! The store's own guards on key changes, without the HTTP handlers in
//! front: a race or a handler bug must still not revoke the wrong key,
//! reuse a code, or cross agents. Runs on SQLite always and on Postgres
//! when `TEST_DATABASE_URL` names a server.

mod common;

use assay_auth::store::lifecycle::{
    AgentEvent, EventQuery, KEY_ACTIVE, KeyChange, KeyChangeOutcome, ProfileUpdate, ReenrolCode,
    RevokeKeys,
};
use assay_auth::store::{
    AgentIdentityStore, AgentInstance, AgentKey, Blueprint, ClaimOutcome, User, UserStore,
};
use serde_json::json;

const TENANT: &str = "usr_store01";

fn instance(id: &str, slug: &str) -> AgentInstance {
    AgentInstance {
        id: id.to_string(),
        blueprint_id: "bpt_store".to_string(),
        tenant_id: TENANT.to_string(),
        slug: slug.to_string(),
        display_name: slug.to_string(),
        did: format!("did:web:identity.example.test:{TENANT}:{slug}"),
        public_key: format!("pk-{id}"),
        status: "active".to_string(),
        card_signature: None,
        card_statement: None,
        custody: "client".to_string(),
        enrolled_by: None,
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
        added_by: None,
    }
}

fn change(instance_id: &str, revoke: RevokeKeys, new_key_id: &str) -> KeyChange {
    KeyChange {
        tenant_id: TENANT.to_string(),
        instance_id: instance_id.to_string(),
        revoke,
        new_key: key(instance_id, new_key_id),
        consume_code: None,
        enrolled_by: None,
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
        issued_by: None,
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
    for u in ["usr_earlier", "usr_binder"] {
        unverified(users, u).await;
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
        .update_instance(TENANT, "inst_b", None, Some("revoked"), None)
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
        did: format!("did:web:identity.example.test:{TENANT}:{instance_id}"),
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
            .transfer_to_engine_custody(&transfer_event("usr_other", "inst_c"), 0)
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
            .transfer_to_engine_custody(&transfer_event(TENANT, "inst_s"), 0)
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

    assert!(
        store
            .set_enrolled_by(TENANT, "inst_c", "usr_earlier", 0)
            .await
            .unwrap()
    );
    let moved = transfer_event(TENANT, "inst_c");
    assert!(
        !store.transfer_to_engine_custody(&moved, 1).await.unwrap(),
        "an approval from before the account changed hands moves nothing"
    );
    let inst = store.get_instance(TENANT, "inst_c").await.unwrap().unwrap();
    assert_eq!(inst.custody, "client");
    assert_eq!(inst.enrolled_by.as_deref(), Some("usr_earlier"));
    assert!(store.transfer_to_engine_custody(&moved, 0).await.unwrap());
    let inst = store.get_instance(TENANT, "inst_c").await.unwrap().unwrap();
    assert_eq!(inst.custody, "engine");
    assert_eq!(
        inst.enrolled_by.as_deref(),
        Some(TENANT),
        "whoever takes custody answers for the agent"
    );
    assert_eq!(
        inst.did,
        "did:web:identity.example.test:usr_store01:cccccccccccc"
    );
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
            .transfer_to_engine_custody(&transfer_event(TENANT, "inst_c"), 0)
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
            .update_instance(TENANT, "inst_c", Some("pk-owner-late"), None, None)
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

/// Who enrolled an agent survives every read path, and only a key change
/// that names a new enroller, or a binding, replaces it; each key keeps
/// whoever added it.
async fn enroller_round_trips(store: &dyn AgentIdentityStore) {
    assert!(
        !store
            .rename_instance("usr_someone_else", "inst_b", "Eve")
            .await
            .unwrap(),
        "another tenant cannot rename the agent"
    );
    let b = store.get_instance(TENANT, "inst_b").await.unwrap().unwrap();
    assert_eq!(b.display_name, "bbbbbbbbbbbb");
    let mut e = instance("inst_e", "eeeeeeeeeeee");
    e.enrolled_by = Some("usr_enroller".to_string());
    store.create_instance(&e).await.unwrap();
    let enroller = || async {
        store
            .get_instance(TENANT, "inst_e")
            .await
            .unwrap()
            .unwrap()
            .enrolled_by
    };
    assert_eq!(enroller().await.as_deref(), Some("usr_enroller"));
    let by_did = store.get_instance_by_did(&e.did).await.unwrap().unwrap();
    let by_slug = store
        .get_instance_by_slug(TENANT, &e.slug)
        .await
        .unwrap()
        .unwrap();
    let listed = store.list_instances(TENANT, None).await.unwrap();
    let listed = listed.iter().find(|i| i.id == "inst_e").unwrap();
    for (path, got) in [
        ("did", &by_did.enrolled_by),
        ("slug", &by_slug.enrolled_by),
        ("list", &listed.enrolled_by),
    ] {
        assert_eq!(got.as_deref(), Some("usr_enroller"), "{path}");
    }

    let mut c = code("h_e", "inst_e", 1e12);
    c.issued_by = Some("usr_issuer".to_string());
    store.create_reenrol_code(&c).await.unwrap();
    let stored = store.get_reenrol_code("h_e").await.unwrap().unwrap();
    assert_eq!(stored.issued_by.as_deref(), Some("usr_issuer"));

    let adder = |key_id: &'static str| async move {
        let keys = store.list_keys("inst_e").await.unwrap();
        let tenant_keys = store.list_tenant_keys(TENANT).await.unwrap();
        let by_instance = keys.iter().find(|k| k.key_id == key_id).unwrap();
        let by_tenant = tenant_keys
            .iter()
            .find(|k| k.instance_id == "inst_e" && k.key_id == key_id)
            .unwrap();
        assert_eq!(by_instance.added_by, by_tenant.added_by, "{key_id}");
        by_instance.added_by.clone()
    };
    assert_eq!(
        adder("key-1").await.as_deref(),
        Some("usr_enroller"),
        "the first key is the enroller's"
    );
    let mut plain = change("inst_e", RevokeKeys::None, "key-e2");
    plain.new_key.added_by = Some("usr_adder".to_string());
    assert_eq!(
        store.apply_key_change(&plain).await.unwrap(),
        KeyChangeOutcome::Applied
    );
    assert_eq!(adder("key-e2").await.as_deref(), Some("usr_adder"));
    assert_eq!(adder("key-1").await.as_deref(), Some("usr_enroller"));
    assert_eq!(enroller().await.as_deref(), Some("usr_enroller"));
    plain.new_key.key_id = "key-e3".to_string();
    plain.consume_code = Some(("h_none".to_string(), 30.0));
    plain.enrolled_by = Some("usr_rejected".to_string());
    assert_eq!(
        store.apply_key_change(&plain).await.unwrap(),
        KeyChangeOutcome::CodeRejected
    );
    assert_eq!(enroller().await.as_deref(), Some("usr_enroller"));
    let mut redeem = change("inst_e", RevokeKeys::AllActive, "key-e4");
    redeem.consume_code = Some(("h_e".to_string(), 30.0));
    redeem.enrolled_by = Some("usr_issuer".to_string());
    redeem.new_key.added_by = Some("usr_issuer".to_string());
    assert_eq!(
        store.apply_key_change(&redeem).await.unwrap(),
        KeyChangeOutcome::Applied
    );
    assert_eq!(adder("key-e4").await.as_deref(), Some("usr_issuer"));
    assert_eq!(enroller().await.as_deref(), Some("usr_issuer"));

    assert!(
        store
            .update_instance(
                TENANT,
                "inst_e",
                Some("pk-replaced"),
                None,
                Some((TENANT, 0))
            )
            .await
            .unwrap()
    );
    let keys = store.list_keys("inst_e").await.unwrap();
    let replaced = keys.iter().find(|k| k.is_active()).unwrap();
    assert_eq!(replaced.public_key, "pk-replaced");
    assert_eq!(replaced.added_by.as_deref(), Some(TENANT));
    assert_eq!(
        enroller().await.as_deref(),
        Some(TENANT),
        "whoever replaces every key answers for the agent"
    );

    for (hash, issuer, after) in [
        ("h_keep_own", TENANT, Some(TENANT)),
        ("h_keep_other", "usr_admin", None),
    ] {
        let mut c = code(hash, "inst_e", 1e12);
        c.keep_existing_keys = true;
        c.issued_by = Some(issuer.to_string());
        store.create_reenrol_code(&c).await.unwrap();
        let mut keep = change("inst_e", RevokeKeys::None, &format!("key-{hash}"));
        keep.consume_code = Some((hash.to_string(), 30.0));
        keep.new_key.added_by = Some(issuer.to_string());
        assert_eq!(
            store.apply_key_change(&keep).await.unwrap(),
            KeyChangeOutcome::Applied
        );
        assert_eq!(
            enroller().await.as_deref(),
            after,
            "a key added under {issuer}'s code"
        );
    }

    assert!(
        !store
            .set_enrolled_by("usr_someone_else", "inst_e", "usr_binder", 0)
            .await
            .unwrap()
    );
    assert!(
        !store
            .set_enrolled_by(TENANT, "inst_e", "usr_binder", 1)
            .await
            .unwrap(),
        "a binding approved before the account changed hands names no one"
    );
    assert_ne!(enroller().await.as_deref(), Some("usr_binder"));
    assert!(
        store
            .set_enrolled_by(TENANT, "inst_e", "usr_binder", 0)
            .await
            .unwrap()
    );
    assert_eq!(enroller().await.as_deref(), Some("usr_binder"));
}

/// An instance or re-enrol code written for a request authenticated before
/// a takeover carries the old `auth_epoch` (0 for the seeded user) and
/// lands nowhere; a refused code leaves the earlier one live.
async fn epoch_bound_writes(store: &dyn AgentIdentityStore) {
    let mut inst = instance("inst_epoch", "epochepochep");
    inst.enrolled_by = Some(TENANT.to_string());
    assert!(!store.create_instance_at_epoch(&inst, 1).await.unwrap());
    assert!(
        store
            .get_instance(TENANT, "inst_epoch")
            .await
            .unwrap()
            .is_none()
    );
    assert!(store.list_keys("inst_epoch").await.unwrap().is_empty());
    assert!(store.create_instance_at_epoch(&inst, 0).await.unwrap());
    assert!(
        store
            .get_instance(TENANT, "inst_epoch")
            .await
            .unwrap()
            .is_some()
    );

    let issued = |hash: &str| {
        let mut c = code(hash, "inst_epoch", 1e12);
        c.issued_by = Some(TENANT.to_string());
        c
    };
    assert!(
        store
            .create_reenrol_code_at_epoch(&issued("h_epoch_now"), 0)
            .await
            .unwrap()
    );
    assert!(
        !store
            .create_reenrol_code_at_epoch(&issued("h_epoch_stale"), 1)
            .await
            .unwrap()
    );
    assert!(
        store
            .get_reenrol_code("h_epoch_stale")
            .await
            .unwrap()
            .is_none()
    );
    let live = store
        .get_reenrol_code("h_epoch_now")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live.used_at, None, "a refused code voids nothing");
    assert!(
        !store
            .update_instance(
                TENANT,
                "inst_epoch",
                Some("pk-stale"),
                None,
                Some((TENANT, 1))
            )
            .await
            .unwrap(),
        "a key replacement by a taken-over account lands nowhere"
    );
    let keys = store.list_keys("inst_epoch").await.unwrap();
    assert!(keys.iter().all(|k| k.public_key != "pk-stale"));
    assert!(
        store
            .update_instance(
                TENANT,
                "inst_epoch",
                Some("pk-now"),
                None,
                Some((TENANT, 0))
            )
            .await
            .unwrap()
    );
}

async fn unverified(users: &dyn UserStore, id: &str) {
    users
        .create_user(&User {
            id: id.to_string(),
            email: Some(format!("{id}@example.com")),
            email_verified: false,
            display_name: None,
            created_at: 1.0,
            did_slug: None,
        })
        .await
        .unwrap();
}

/// A squatter's own tenant settings, an audit sink above all, do not
/// survive a claim; an erasure hold is a record an operator must see.
/// Every identity event the store wrote is a row in the tenant's audit chain.
async fn identity_events_are_chained(count: impl AsyncFn(&str) -> i64) {
    let events = count("SELECT COUNT(*) FROM auth.agent_identity_events").await;
    assert!(events > 0);
    assert_eq!(
        count("SELECT COUNT(*) FROM auth.tenant_audit WHERE seq IS NOT NULL").await,
        events
    );
}

/// An identity event lost before the tenant's first audit append is
/// still counted, on a genesis head.
async fn a_drop_before_any_append_is_counted(
    store: &dyn AgentIdentityStore,
    count: impl AsyncFn(&str) -> i64,
) {
    store.record_dropped("usr_never_appended").await.unwrap();
    store.record_dropped("usr_never_appended").await.unwrap();
    assert_eq!(
        count(
            "SELECT dropped * 10 + seq FROM auth.tenant_audit_head \
             WHERE tenant_id = 'usr_never_appended'"
        )
        .await,
        20
    );
}

/// A code lands only while its issuer holds admin or owner in the tenant:
/// the founder by default, unless a member row says otherwise.
async fn a_code_needs_an_issuer_who_holds_admin(
    store: &dyn AgentIdentityStore,
    exec: impl AsyncFn(&str),
) {
    for (role, lands) in [
        ("admin", true),
        ("member", false),
        ("none", false),
        ("owner", true),
    ] {
        exec(&format!(
            "INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at)
             VALUES ('{TENANT}', '{TENANT}', '{role}', 0, 0)
             ON CONFLICT (tenant_id, user_id) DO UPDATE SET role = excluded.role"
        ))
        .await;
        let hash = format!("h_role_{role}");
        let mut c = code(&hash, "inst_epoch", 1e12);
        c.issued_by = Some(TENANT.to_string());
        assert_eq!(
            store.create_reenrol_code_at_epoch(&c, 0).await.unwrap(),
            lands,
            "{role}"
        );
        assert_eq!(
            store.get_reenrol_code(&hash).await.unwrap().is_some(),
            lands,
            "{role}"
        );
    }
    exec("DELETE FROM auth.tenant_members").await;
}

/// A founder has no member row to lock: a code issued while the founder's
/// removal is in flight waits for it, then lands only if the founder
/// still holds the tenant.
#[cfg(feature = "backend-postgres")]
async fn a_founder_removal_in_flight_holds_up_a_code(pool: &sqlx::PgPool) {
    let mut removal = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('tenant_members:' || $1))")
        .bind(TENANT)
        .execute(&mut *removal)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at)
         VALUES ($1, $1, 'none', 0, 0)",
    )
    .bind(TENANT)
    .execute(&mut *removal)
    .await
    .unwrap();
    let store = assay_auth::store::PostgresAgentIdentityStore::new(pool.clone());
    let issue = tokio::spawn(async move {
        let mut c = code("h_founder_leaving", "inst_epoch", 1e12);
        c.issued_by = Some(TENANT.to_string());
        assay_auth::store::AgentLifecycleStore::create_reenrol_code_at_epoch(&store, &c, 0)
            .await
            .unwrap()
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    removal.commit().await.unwrap();
    assert!(
        !issue.await.unwrap(),
        "a code from a founder removed meanwhile is refused"
    );
    sqlx::query("DELETE FROM auth.tenant_members")
        .execute(pool)
        .await
        .unwrap();
}

async fn claim_leaves_no_tenant_settings(
    users: &dyn UserStore,
    exec: impl AsyncFn(&str),
    count: impl AsyncFn(&str) -> i64,
) {
    let u = "usr_claim_cfg";
    unverified(users, u).await;
    for stmt in [
        "INSERT INTO auth.audit_sinks (tenant_id, url, secret_enc, cursor_seq, created_at, updated_at)
         VALUES ('usr_claim_cfg', 'https://squatter.example/sink', 'enc', 0, 1.0, 1.0)",
        "INSERT INTO auth.audit_settings (tenant_id, retention_days, updated_at)
         VALUES ('usr_claim_cfg', 1, 1.0)",
        "INSERT INTO auth.grant_request_blocks (tenant_id, blocked_tenant, created_at)
         VALUES ('usr_claim_cfg', 'usr_store01', 1.0)",
        "INSERT INTO auth.messaging_policy (tenant_id, agent_messaging_default, updated_at)
         VALUES ('usr_claim_cfg', 'deny', 1.0)",
    ] {
        exec(stmt).await;
    }
    let ClaimOutcome::Claimed(revoked) = users.claim_unverified_account(u, 2.0).await.unwrap()
    else {
        panic!("tenant settings alone do not hold up a claim");
    };
    for (label, table) in [
        ("audit sink", "audit_sinks"),
        ("audit settings", "audit_settings"),
        ("grant request blocks", "grant_request_blocks"),
        ("messaging policy", "messaging_policy"),
    ] {
        assert!(revoked.contains(&(label, 1)), "{label}: {revoked:?}");
        let left = count(&format!(
            "SELECT COUNT(*) FROM auth.{table} WHERE tenant_id = 'usr_claim_cfg'"
        ))
        .await;
        assert_eq!(left, 0, "{table}");
    }

    for (n, hold) in [
        "('usr_claim_hold0', 'usr_store01', 'usr_claim_hold0', 1.0)",
        "('usr_store01', 'usr_claim_hold1', 'usr_store01', 1.0)",
        "('usr_store01', 'usr_store01', 'usr_claim_hold2', 1.0)",
    ]
    .into_iter()
    .enumerate()
    {
        let u = format!("usr_claim_hold{n}");
        unverified(users, &u).await;
        exec(&format!(
            "INSERT INTO auth.erasure_holds (tenant_id, user_id, placed_by, created_at) VALUES {hold}"
        ))
        .await;
        assert_eq!(
            users.claim_unverified_account(&u, 2.0).await.unwrap(),
            ClaimOutcome::Refused(vec!["erasure holds"]),
            "{hold}"
        );
        exec("DELETE FROM auth.erasure_holds").await;
    }
}

/// An agent the account enrolled, a key it added, or a live re-enrol code it
/// issued, in another tenant is still the account's: the claim refuses.
async fn claim_refuses_what_it_enrolled_elsewhere(
    users: &dyn UserStore,
    store: &dyn AgentIdentityStore,
    exec: impl AsyncFn(&str),
) {
    let u = "usr_claim_enrol";
    unverified(users, u).await;
    let mut inst = instance("inst_enrol", "enrolenrolen");
    inst.enrolled_by = Some(u.to_string());
    store.create_instance(&inst).await.unwrap();
    assert_eq!(
        users.claim_unverified_account(u, 2.0).await.unwrap(),
        ClaimOutcome::Refused(vec!["agent instances", "agent keys"])
    );
    exec("UPDATE auth.agent_instances SET enrolled_by = NULL WHERE id = 'inst_enrol'").await;
    assert_eq!(
        users.claim_unverified_account(u, 2.0).await.unwrap(),
        ClaimOutcome::Refused(vec!["agent keys"]),
        "a key the account added"
    );
    exec("UPDATE auth.agent_keys SET added_by = NULL WHERE instance_id = 'inst_enrol'").await;
    let mut c = code("h_enrol", "inst_enrol", 1e12);
    c.issued_by = Some(u.to_string());
    store.create_reenrol_code(&c).await.unwrap();
    assert_eq!(
        users.claim_unverified_account(u, 2.0).await.unwrap(),
        ClaimOutcome::Refused(vec!["agent re-enrolment codes"])
    );
    exec("UPDATE auth.agent_reenrol_codes SET used_at = 3.0 WHERE code_hash = 'h_enrol'").await;
    assert!(matches!(
        users.claim_unverified_account(u, 2.0).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
}

#[cfg(feature = "backend-sqlite")]
#[tokio::test]
async fn store_guards_hold_sqlite() {
    let pool = common::setup_sqlite().await;
    let users = assay_auth::store::SqliteUserStore::new(pool.clone());
    let store = assay_auth::store::SqliteAgentIdentityStore::new(pool.clone());
    seed(&users, &store).await;
    guards_hold(&store).await;
    custody_transfer_holds(&store).await;
    enroller_round_trips(&store).await;
    epoch_bound_writes(&store).await;
    let exec = async |sql: &str| {
        sqlx::query(sql).execute(&pool).await.unwrap();
    };
    a_code_needs_an_issuer_who_holds_admin(&store, exec).await;
    let count =
        async |sql: &str| -> i64 { sqlx::query_scalar(sql).fetch_one(&pool).await.unwrap() };
    identity_events_are_chained(&count).await;
    a_drop_before_any_append_is_counted(&store, &count).await;
    claim_leaves_no_tenant_settings(&users, exec, count).await;
    claim_refuses_what_it_enrolled_elsewhere(&users, &store, exec).await;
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
    assay_auth::store::configure_did_host("identity.example.test", Some("previous.example.test"))
        .unwrap();
    assay_auth::schema::migrate_postgres(&pool)
        .await
        .expect("migrate");
    let users = assay_auth::store::PostgresUserStore::new(pool.clone());
    let store = assay_auth::store::PostgresAgentIdentityStore::new(pool.clone());
    seed(&users, &store).await;
    guards_hold(&store).await;
    custody_transfer_holds(&store).await;
    enroller_round_trips(&store).await;
    epoch_bound_writes(&store).await;
    let exec = async |sql: &str| {
        sqlx::query(sql).execute(&pool).await.unwrap();
    };
    a_code_needs_an_issuer_who_holds_admin(&store, exec).await;
    a_founder_removal_in_flight_holds_up_a_code(&pool).await;
    let count =
        async |sql: &str| -> i64 { sqlx::query_scalar(sql).fetch_one(&pool).await.unwrap() };
    identity_events_are_chained(&count).await;
    a_drop_before_any_append_is_counted(&store, &count).await;
    claim_leaves_no_tenant_settings(&users, exec, count).await;
    claim_refuses_what_it_enrolled_elsewhere(&users, &store, exec).await;
    pool.close().await;
    sqlx::query(&format!("DROP DATABASE IF EXISTS {name}"))
        .execute(&admin)
        .await
        .unwrap();
}

//! Rows naming DIDs on the retired domain, and the counts that prove auth
//! V33 and mail V7 moved every one of them.

pub const OLD: &str = "did:web:agentid.rs:";
pub const NEW: &str = "did:web:neutronid.ai:";

/// Cells holding an old-prefix DID in [`SEED`].
pub const SEEDED: i64 = 17;

pub const SEED: &str = "
INSERT INTO auth.users (id, created_at) VALUES ('usr_o', 1);
INSERT INTO auth.tenants (tenant_id, name, created_at, did)
    VALUES ('usr_o', 'Org', 1, 'did:web:agentid.rs:usr_o');
INSERT INTO auth.tenant_members (tenant_id, user_id, role, created_at, updated_at)
    VALUES ('usr_o', 'usr_o', 'owner', 1, 1);
INSERT INTO auth.agent_blueprints (id, tenant_id, display_name, harness, transport, created_at, updated_at)
    VALUES ('bp_o', 'usr_o', 'B', 'h', 't', 1, 1);
INSERT INTO auth.agent_instances (id, blueprint_id, tenant_id, slug, display_name, did, public_key,
        enrolled_by, created_at)
    VALUES ('ai_o', 'bp_o', 'usr_o', 'bot', 'Bot', 'did:web:agentid.rs:usr_o:bot', 'pk', 'usr_o', 1);
INSERT INTO auth.authz_grants (principal, org, scope, policy, source, granted_by, granted_at)
    VALUES ('did:web:agentid.rs:usr_o:bot', 'usr_o', 'org', 'read', 'test', 'did:web:agentid.rs:usr_o:peer', 1),
           ('usr_o', 'usr_o', 'org/usr_o', 'role:owner', 'membership', NULL, 1),
           ('usr_o', 'usr_o', 'org/usr_o/agent/did:web:agentid.rs:usr_o:bot', 'role:viewer', 'test', NULL, 1);
INSERT INTO auth.zanzibar_tuples (object_type, object_id, relation, subject_type, subject_id, created_at)
    VALUES ('agentid_agent', 'did:web:agentid.rs:usr_o:bot', 'message_send',
            'agentid_agent', 'did:web:agentid.rs:usr_o:peer', 1);
INSERT INTO auth.subscriptions (id, subscriber_tenant_id, service_tenant_id, service_slug,
        service_did, plan, created_at, updated_at)
    VALUES ('sub_o', 'usr_o', 'usr_o', 'svc', 'did:web:agentid.rs:usr_o:svc', 'free', 1, 1);
INSERT INTO auth.grant_requests (id, tenant_id, object, relation, subject, status, requested_by, created_at)
    VALUES ('gr_o', 'usr_o', 'agentid_agent:did:web:agentid.rs:usr_o:bot', 'message_send',
            'agentid_agent:did:web:agentid.rs:usr_o:peer', 'pending', 'did:web:agentid.rs:usr_o:peer', 1);
INSERT INTO mail.messages (id, tenant_id, sender_did, recipient_did, recipient_tenant_id, thread_id,
        kind, body, created_at)
    VALUES ('msg_o', 'usr_o', 'did:web:agentid.rs:usr_o:peer', 'did:web:agentid.rs:usr_o:bot',
            'usr_o', 'msg_o', 'message', 'hi', 1);
INSERT INTO mail.message_refs (message_id, sender_did, message_ref, task_id)
    VALUES ('msg_o', 'did:web:agentid.rs:usr_o:peer', 'msg_o', 'msg_o');
INSERT INTO mail.deliveries (message_id, recipient_did, created_at)
    VALUES ('msg_o', 'did:web:agentid.rs:usr_o:bot', 1);
INSERT INTO mail.delivery_settings (did, tenant_id, mode, updated_by, updated_at)
    VALUES ('did:web:agentid.rs:usr_o:bot', 'usr_o', 'pull', 'did:web:agentid.rs:usr_o:bot', 1);
";

/// Cells across every migrated column whose value contains `prefix`.
pub fn cells_with(prefix: &str) -> String {
    let sums: Vec<String> = assay_auth::store::schema_v33::DID_COLUMNS
        .iter()
        .chain(assay_mail::schema_v7::DID_COLUMNS)
        .map(|(t, c)| format!("(SELECT COUNT(*) FROM {t} WHERE {c} LIKE '%{prefix}%')"))
        .collect();
    format!("SELECT {}", sums.join(" + "))
}

/// 1 while the founder holds the owner grant on their Org.
pub const OWNER_GRANT: &str = "SELECT COUNT(*) FROM auth.authz_grants
    WHERE principal = 'usr_o' AND scope = 'org/usr_o' AND policy = 'role:owner'";

/// 1 when the Org, found by its new DID, is still owned by its founder.
pub const OWNER_OF_ORG: &str = "SELECT COUNT(*) FROM auth.tenants t
    JOIN auth.tenant_members m ON m.tenant_id = t.tenant_id
    WHERE t.did = 'did:web:neutronid.ai:usr_o' AND m.user_id = 'usr_o' AND m.role = 'owner'";

/// Seed [`SEED`], run `$migrate` twice, and check every old-prefix cell
/// moved, none was lost or doubled, and the founder still owns the Org.
macro_rules! assert_dids_move {
    ($pool:expr, $migrate:expr) => {{
        let pool = $pool;
        sqlx::raw_sql(did_domain::SEED)
            .execute(&pool)
            .await
            .expect("seed");
        let count = |sql: String| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>(&sql)
                    .fetch_one(&pool)
                    .await
                    .expect("count")
            }
        };
        let old = did_domain::cells_with(did_domain::OLD);
        let new = did_domain::cells_with(did_domain::NEW);
        assert_eq!(count(old.clone()).await, did_domain::SEEDED);
        let new_before = count(new.clone()).await;
        sqlx::query(
            "DELETE FROM engine.migrations WHERE (module = 'auth' AND version >= 33) \
             OR (module = 'mail' AND version >= 7)",
        )
        .execute(&pool)
        .await
        .expect("forget the applied versions");
        for _ in 0..2 {
            $migrate(pool.clone()).await;
            assert_eq!(count(old.clone()).await, 0);
            assert_eq!(count(new.clone()).await, new_before + did_domain::SEEDED);
        }
        assert_eq!(count(did_domain::OWNER_OF_ORG.into()).await, 1);
        sqlx::query("UPDATE mail.delivery_settings SET did = 'did:web:agentid.rs:usr_o:bot'")
            .execute(&pool)
            .await
            .expect("plant a mail old-prefix row after the migration");
        sqlx::query(
            "UPDATE auth.authz_grants SET granted_by = 'did:web:agentid.rs:usr_o:peer' \
             WHERE principal = 'usr_o' AND policy = 'role:owner'",
        )
        .execute(&pool)
        .await
        .expect("plant an auth old-prefix row after the migration");
        $migrate(pool.clone()).await;
        assert_eq!(
            count(old.clone()).await,
            2,
            "the rewrite ran again; it must run once, in auth and in mail"
        );
        assert_eq!(
            count(did_domain::OWNER_GRANT.into()).await,
            1,
            "the founder keeps role:owner"
        );
    }};
}

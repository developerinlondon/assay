//! The operator purge reaches the mail module: a purged account's agents
//! lose their mail endpoints, which only happens when the CLI registers
//! the same removal hook the engine does.

#![cfg(all(feature = "mail", feature = "backend-sqlite"))]

use assay_engine::EngineConfig;
use assay_engine::init::EngineBoot;

const EMAIL: &str = "owner@example.com";
const USER: &str = "usr_purge01";
const DID: &str = "did:web:agentid.example:usr_purge01:agent1";

async fn exec(pool: &sqlx::SqlitePool, sql: &str, binds: &[&str]) {
    let mut q = sqlx::query(sql);
    for b in binds {
        q = q.bind(*b);
    }
    q.execute(pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn purging_an_account_drops_its_agents_mail_endpoints() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("engine.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
auto_enable_modules = ["mail"]

[server]
bind_addr = "127.0.0.1:0"

[backend]
type = "sqlite"
path = "{}"

[logging]
level = "error"
format = "pretty"
"#,
            tmp.path().join("engine.db").display()
        ),
    )
    .unwrap();
    let cfg = EngineConfig::from_file(&cfg_path).unwrap();

    let EngineBoot::Sqlite(boot) = EngineBoot::run(&cfg).await.unwrap() else {
        panic!("sqlite backend expected");
    };
    assert!(boot.modules.iter().any(|m| m == "mail"));
    let pool = boot.pool.clone();
    exec(
        &pool,
        "INSERT INTO auth.users (id, email, email_verified, display_name, created_at) \
         VALUES (?, ?, 1, 'Owner', 1.0)",
        &[USER, EMAIL],
    )
    .await;
    exec(
        &pool,
        "INSERT INTO auth.agent_blueprints (id, tenant_id, display_name, harness, transport, created_at, updated_at) \
         VALUES ('bp1', ?, 'bp', 'h', 't', 1.0, 1.0)",
        &[USER],
    )
    .await;
    exec(
        &pool,
        "INSERT INTO auth.agent_instances (id, blueprint_id, tenant_id, slug, display_name, did, public_key, created_at) \
         VALUES ('ai1', 'bp1', ?, 'agent1', 'Agent 1', ?, 'pk', 1.0)",
        &[USER, DID],
    )
    .await;
    exec(
        &pool,
        "INSERT INTO mail.endpoints (id, did, tenant_id, kind, url, secret_enc, created_by, created_at, updated_at) \
         VALUES ('ep1', ?, ?, 'webhook', 'https://example.test/hook', 'x', ?, 1.0, 1.0)",
        &[DID, USER, USER],
    )
    .await;
    let endpoints = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mail.endpoints WHERE did = ?")
            .bind(DID)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert_eq!(endpoints().await, 1);

    let plan = assay_engine::purge_account_by_email(&cfg, EMAIL, true)
        .await
        .unwrap()
        .expect("the account exists");
    assert_eq!(plan.user_id, USER);
    assert_eq!(endpoints().await, 0, "the agent's mail endpoint is gone");
}

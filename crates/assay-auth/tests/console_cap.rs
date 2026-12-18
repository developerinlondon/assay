//! The per-owner cap on connected metadata-document clients. Each such
//! client draws on one shared refresh budget, so the cap must hold under
//! concurrent approvals, count only the owner's own live state, and free a
//! slot when the owner disconnects a client or its agent is revoked.

#![cfg(all(feature = "backend-sqlite", feature = "auth-oidc-provider"))]

mod common;

use std::sync::Arc;

use assay_auth::oidc_provider::mcp::connections::{CIMD_CONNECTIONS_PER_OWNER, connect_agent};
use assay_auth::oidc_provider::mcp::grant::AgentChoice;
use assay_auth::oidc_provider::mcp::{McpConfig, McpProvider, SqliteMcpStore};
use assay_auth::oidc_provider::types::OidcClient;
use assay_auth::store::{
    AgentIdentityStore, SqliteAgentIdentityStore, SqliteUserStore, User, UserStore,
};

const OWNER: &str = "usr_owner01";
const OTHER: &str = "usr_other02";

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn client(n: usize) -> OidcClient {
    OidcClient::new(
        format!("https://app{n}.example.com/client.json"),
        "App",
        now(),
    )
}

fn fresh() -> AgentChoice {
    AgentChoice::New {
        name: "agent".to_string(),
    }
}

async fn setup() -> (McpProvider, Arc<SqliteAgentIdentityStore>) {
    let pool = common::setup_sqlite().await;
    let users = SqliteUserStore::new(pool.clone());
    for id in [OWNER, OTHER] {
        users
            .create_user(&User {
                id: id.to_string(),
                email: Some(format!("{id}@example.com")),
                email_verified: true,
                display_name: None,
                created_at: 1.0,
                did_slug: None,
            })
            .await
            .unwrap();
    }
    let mcp = McpProvider::new(
        McpConfig::new("https://agentid.example/mcp"),
        SqliteMcpStore::new(pool.clone()).into_dyn(),
    );
    (mcp, Arc::new(SqliteAgentIdentityStore::new(pool)))
}

async fn connect(
    mcp: &McpProvider,
    store: &SqliteAgentIdentityStore,
    tenant: &str,
    n: usize,
) -> bool {
    connect_agent(
        mcp,
        store,
        tenant,
        tenant,
        0,
        &client(n),
        fresh(),
        &[],
        false,
    )
    .await
    .is_ok()
}

#[tokio::test]
async fn concurrent_approvals_never_push_an_owner_past_the_cap() {
    let (mcp, store) = setup().await;
    let cap = CIMD_CONNECTIONS_PER_OWNER as usize;
    for n in 0..cap - 2 {
        assert!(connect(&mcp, &store, OWNER, n).await);
    }
    for n in 100..130 {
        assert!(connect(&mcp, &store, OTHER, n).await || n >= 100 + cap);
    }
    let s = store.as_ref();
    let results = tokio::join!(
        connect(&mcp, s, OWNER, 200),
        connect(&mcp, s, OWNER, 201),
        connect(&mcp, s, OWNER, 202),
        connect(&mcp, s, OWNER, 203),
        connect(&mcp, s, OWNER, 204),
        connect(&mcp, s, OWNER, 205),
    );
    let won = [
        results.0, results.1, results.2, results.3, results.4, results.5,
    ]
    .iter()
    .filter(|ok| **ok)
    .count();
    let live = mcp
        .store
        .count_live_connections(OWNER, "cimd", now())
        .await
        .unwrap();
    assert!(won <= 2, "at most the two free slots are taken, got {won}");
    assert!(live <= CIMD_CONNECTIONS_PER_OWNER, "live {live}");
    assert_eq!(
        live as usize,
        cap - 2 + won,
        "refused approvals leave no row behind"
    );
    let other = mcp
        .store
        .count_live_connections(OTHER, "cimd", now())
        .await
        .unwrap();
    assert_eq!(
        other, CIMD_CONNECTIONS_PER_OWNER,
        "another owner's rows are their own"
    );
}

#[tokio::test]
async fn a_full_owner_is_refused_until_a_slot_is_freed() {
    let (mcp, store) = setup().await;
    let cap = CIMD_CONNECTIONS_PER_OWNER as usize;
    for n in 0..cap {
        assert!(connect(&mcp, &store, OWNER, n).await);
    }
    let refused = connect_agent(
        &mcp,
        store.as_ref(),
        OWNER,
        OWNER,
        0,
        &client(99),
        fresh(),
        &[],
        false,
    )
    .await;
    assert!(
        refused
            .err()
            .unwrap()
            .to_string()
            .contains("Disconnect one")
    );
    assert!(
        connect_agent(
            &mcp,
            store.as_ref(),
            OWNER,
            OWNER,
            0,
            &OidcClient::new("example-app", "App", now()),
            fresh(),
            &[],
            false
        )
        .await
        .is_ok(),
        "only metadata-document clients are capped"
    );

    assert!(
        mcp.store
            .disconnect(OWNER, &client(0).client_id)
            .await
            .unwrap()
    );
    assert!(
        connect(&mcp, &store, OWNER, 99).await,
        "a disconnect frees a slot"
    );
    assert!(!connect(&mcp, &store, OWNER, 98).await);

    let bound = mcp.store.list_connections(OWNER, now()).await.unwrap();
    let instance = bound
        .iter()
        .find(|c| c.client_id == client(1).client_id)
        .and_then(|c| c.instance_id.clone())
        .unwrap();
    store
        .update_instance(OWNER, &instance, None, Some("revoked"), None)
        .await
        .unwrap();
    assert!(
        connect(&mcp, &store, OWNER, 98).await,
        "a dead connection holds no slot"
    );
}

#[tokio::test]
async fn reconnecting_the_same_client_does_not_take_a_second_slot() {
    let (mcp, store) = setup().await;
    let cap = CIMD_CONNECTIONS_PER_OWNER as usize;
    for n in 0..cap {
        assert!(connect(&mcp, &store, OWNER, n).await);
    }
    assert!(
        connect(&mcp, &store, OWNER, 3).await,
        "re-approval of a connected client"
    );
    let live = mcp
        .store
        .count_live_connections(OWNER, "cimd", now())
        .await
        .unwrap();
    assert_eq!(live, CIMD_CONNECTIONS_PER_OWNER);
}

#[tokio::test]
async fn a_refused_reapproval_keeps_the_agent_the_client_is_bound_to() {
    let (mcp, store) = setup().await;
    assert!(connect(&mcp, &store, OWNER, 1).await);
    let bound = |rows: Vec<assay_auth::oidc_provider::mcp::Connection>| {
        rows.into_iter()
            .find(|c| c.client_id == client(1).client_id)
            .unwrap()
    };
    let before = bound(mcp.store.list_connections(OWNER, now()).await.unwrap());
    let refused = connect_agent(
        &mcp,
        store.as_ref(),
        OWNER,
        OWNER,
        0,
        &client(1),
        AgentChoice::Existing {
            instance_id: "inst_nope".to_string(),
            transfer_custody: false,
        },
        &[],
        false,
    )
    .await;
    assert!(refused.is_err());
    let after = bound(mcp.store.list_connections(OWNER, now()).await.unwrap());
    assert_eq!(after.instance_id, before.instance_id);
    assert!(after.instance_id.is_some() && after.live);
}

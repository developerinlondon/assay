//! Auth V34: `auth.oidc_client_services`, the registered service an OIDC
//! client signs users in to. Consent for an Org on such a client installs
//! that Org's subscription to the service. The unique index keeps concurrent
//! installs to one live subscription per Org and service.

pub(crate) const CLIENT_SERVICES_VERSION: i32 = crate::store::schema_v33::DID_DOMAIN_VERSION + 1;

#[cfg(any(feature = "backend-postgres", test))]
pub(crate) const PG_DDL_CLIENT_SERVICES: &str = r#"
CREATE TABLE IF NOT EXISTS auth.oidc_client_services (
    client_id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL,
    slug      TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_auth_subscriptions_one_live
    ON auth.subscriptions (service_did, subscriber_tenant_id)
    WHERE status <> 'revoked';
"#;

#[cfg(feature = "backend-sqlite")]
pub(crate) const SQLITE_DDL_CLIENT_SERVICES: &[(&str, &str)] = &[
    (
        "oidc_client_services",
        "CREATE TABLE IF NOT EXISTS auth.oidc_client_services (
            client_id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, slug TEXT NOT NULL
        )",
    ),
    (
        "idx_subscriptions_one_live",
        "CREATE UNIQUE INDEX IF NOT EXISTS auth.idx_auth_subscriptions_one_live \
         ON subscriptions (service_did, subscriber_tenant_id) WHERE status <> 'revoked'",
    ),
];

macro_rules! client_services_sql {
    ($pool:ty, $conv:expr) => {
        use anyhow::{Context, Result};
        use sqlx::Row;

        pub(crate) async fn set(
            pool: &$pool,
            client_id: &str,
            tenant_id: &str,
            slug: &str,
        ) -> Result<()> {
            sqlx::query(&$conv(
                "INSERT INTO auth.oidc_client_services (client_id, tenant_id, slug)
                 VALUES (?, ?, ?)
                 ON CONFLICT (client_id) DO UPDATE
                     SET tenant_id = excluded.tenant_id, slug = excluded.slug",
            ))
            .bind(client_id)
            .bind(tenant_id)
            .bind(slug)
            .execute(pool)
            .await
            .context("auth.oidc_client_services set")?;
            Ok(())
        }

        pub(crate) async fn get(pool: &$pool, client_id: &str) -> Result<Option<(String, String)>> {
            let row = sqlx::query(&$conv(
                "SELECT tenant_id, slug FROM auth.oidc_client_services WHERE client_id = ?",
            ))
            .bind(client_id)
            .fetch_optional(pool)
            .await
            .context("auth.oidc_client_services get")?;
            Ok(row.map(|r| (r.get("tenant_id"), r.get("slug"))))
        }

        pub(crate) async fn clear(pool: &$pool, client_id: &str) -> Result<bool> {
            let r = sqlx::query(&$conv(
                "DELETE FROM auth.oidc_client_services WHERE client_id = ?",
            ))
            .bind(client_id)
            .execute(pool)
            .await
            .context("auth.oidc_client_services clear")?;
            Ok(r.rows_affected() > 0)
        }
    };
}

#[cfg(feature = "backend-postgres")]
pub(crate) mod pg {
    client_services_sql!(sqlx::PgPool, crate::store::numbered);
}

#[cfg(feature = "backend-sqlite")]
pub(crate) mod sqlite {
    client_services_sql!(sqlx::SqlitePool, str::to_string);
}

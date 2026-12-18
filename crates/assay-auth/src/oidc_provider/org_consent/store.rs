//! `auth.oidc_org_consents`: remembered consent per (user, client, Org).

macro_rules! org_consent_sql {
    ($pool:ty, $conv:expr) => {
        use anyhow::{Context, Result};
        use sqlx::Row;

        use crate::oidc_provider::types::ConsentGrant;

        pub(crate) async fn upsert(pool: &$pool, g: &ConsentGrant, org_id: &str) -> Result<()> {
            sqlx::query(&$conv(
                "INSERT INTO auth.oidc_org_consents (user_id, client_id, org_id, scopes, granted_at)
                 VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT (user_id, client_id, org_id) DO UPDATE
                     SET scopes = excluded.scopes, granted_at = excluded.granted_at",
            ))
            .bind(&g.user_id)
            .bind(&g.client_id)
            .bind(org_id)
            .bind(serde_json::to_string(&g.scopes)?)
            .bind(g.granted_at)
            .execute(pool)
            .await
            .context("auth.oidc_org_consents upsert")?;
            Ok(())
        }

        pub(crate) async fn get(
            pool: &$pool,
            user_id: &str,
            client_id: &str,
            org_id: &str,
        ) -> Result<Option<ConsentGrant>> {
            let row = sqlx::query(&$conv(
                "SELECT scopes, granted_at FROM auth.oidc_org_consents
                 WHERE user_id = ? AND client_id = ? AND org_id = ?",
            ))
            .bind(user_id)
            .bind(client_id)
            .bind(org_id)
            .fetch_optional(pool)
            .await
            .context("auth.oidc_org_consents get")?;
            Ok(row.map(|r| ConsentGrant {
                user_id: user_id.to_string(),
                client_id: client_id.to_string(),
                scopes: serde_json::from_str(&r.get::<String, _>("scopes")).unwrap_or_default(),
                granted_at: r.get("granted_at"),
            }))
        }

        pub(crate) async fn latest(
            pool: &$pool,
            user_id: &str,
            client_id: &str,
        ) -> Result<Option<String>> {
            let row = sqlx::query(&$conv(
                "SELECT org_id FROM auth.oidc_org_consents
                 WHERE user_id = ? AND client_id = ?
                 ORDER BY granted_at DESC LIMIT 1",
            ))
            .bind(user_id)
            .bind(client_id)
            .fetch_optional(pool)
            .await
            .context("auth.oidc_org_consents latest")?;
            Ok(row.map(|r| r.get("org_id")))
        }

        pub(crate) async fn delete_all(pool: &$pool, user_id: &str, client_id: &str) -> Result<()> {
            sqlx::query(&$conv(
                "DELETE FROM auth.oidc_org_consents WHERE user_id = ? AND client_id = ?",
            ))
            .bind(user_id)
            .bind(client_id)
            .execute(pool)
            .await
            .context("auth.oidc_org_consents delete")?;
            Ok(())
        }
    };
}

#[cfg(feature = "backend-postgres")]
pub(crate) mod pg {
    org_consent_sql!(sqlx::PgPool, crate::store::numbered);
}

#[cfg(feature = "backend-sqlite")]
pub(crate) mod sqlite {
    org_consent_sql!(sqlx::SqlitePool, str::to_string);
}

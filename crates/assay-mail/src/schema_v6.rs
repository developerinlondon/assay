//! V6: per-agent delivery mode (push, wake or pull) with its wake settings,
//! the per-contact wake flag, the mode and hold recorded on each delivery,
//! and the owner's notification read mark.

pub const PG_DDL_V6: &str = r#"
ALTER TABLE mail.deliveries ADD COLUMN IF NOT EXISTS mode TEXT;
ALTER TABLE mail.deliveries ADD COLUMN IF NOT EXISTS held INTEGER NOT NULL DEFAULT 0;

CREATE INDEX IF NOT EXISTS idx_mail_messages_recipient_tenant
    ON mail.messages (recipient_tenant_id, id);

CREATE TABLE IF NOT EXISTS mail.delivery_settings (
    did               TEXT PRIMARY KEY,
    tenant_id         TEXT NOT NULL,
    mode              TEXT NOT NULL CHECK (mode IN ('push', 'wake', 'pull')),
    wake_command      TEXT,
    wake_host         TEXT,
    wake_session      TEXT,
    wake_batch_secs   INTEGER NOT NULL DEFAULT 0,
    wake_timeout_secs INTEGER NOT NULL DEFAULT 600,
    wake_cross_tenant INTEGER NOT NULL DEFAULT 0,
    label             TEXT,
    updated_by        TEXT NOT NULL,
    updated_at        DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_mail_delivery_settings_tenant
    ON mail.delivery_settings (tenant_id);

CREATE TABLE IF NOT EXISTS mail.contact_wake (
    recipient_did TEXT NOT NULL,
    contact_did   TEXT NOT NULL,
    tenant_id     TEXT NOT NULL,
    wake          INTEGER NOT NULL,
    updated_at    DOUBLE PRECISION NOT NULL,
    PRIMARY KEY (recipient_did, contact_did)
);

CREATE TABLE IF NOT EXISTS mail.notification_reads (
    tenant_id   TEXT NOT NULL,
    user_id     TEXT NOT NULL,
    read_before DOUBLE PRECISION NOT NULL,
    PRIMARY KEY (tenant_id, user_id)
);
"#;

/// Columns V5 adds to `mail.deliveries`; SQLite has no `ADD COLUMN IF NOT
/// EXISTS`, so the runner adds each only when `table_info` lacks it.
pub const SQLITE_V6_DELIVERY_COLUMNS: &[(&str, &str)] = &[
    ("mode", "ALTER TABLE mail.deliveries ADD COLUMN mode TEXT"),
    (
        "held",
        "ALTER TABLE mail.deliveries ADD COLUMN held INTEGER NOT NULL DEFAULT 0",
    ),
];

pub fn sqlite_ddl_v6() -> Vec<String> {
    crate::schema_v4::split(PG_DDL_V6)
        .into_iter()
        .filter(|s| !s.starts_with("ALTER TABLE"))
        .map(|s| crate::schema_v4::qualify_sqlite_index(&s.replace("DOUBLE PRECISION", "REAL")))
        .collect()
}

#[cfg(feature = "backend-sqlite")]
pub async fn migrate_sqlite_v6(pool: &sqlx::SqlitePool) -> anyhow::Result<()> {
    use anyhow::Context;
    for (column, stmt) in SQLITE_V6_DELIVERY_COLUMNS {
        let (present,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM pragma_table_info('deliveries', 'mail') WHERE name = ?1",
        )
        .bind(column)
        .fetch_one(pool)
        .await
        .context("mail sqlite v6: table_info")?;
        if present == 0 {
            sqlx::query(stmt)
                .execute(pool)
                .await
                .with_context(|| format!("mail sqlite v6: add deliveries.{column}"))?;
        }
    }
    for stmt in sqlite_ddl_v6() {
        sqlx::query(&stmt)
            .execute(pool)
            .await
            .with_context(|| format!("mail sqlite v6: {}", stmt.lines().next().unwrap_or("")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_v6_maps_types_and_qualifies_indexes() {
        let stmts = sqlite_ddl_v6();
        assert!(stmts.iter().all(|s| !s.contains("DOUBLE PRECISION")));
        assert_eq!(
            stmts
                .iter()
                .filter(|s| s.starts_with("CREATE TABLE"))
                .count(),
            3
        );
        for s in stmts.iter().filter(|s| s.contains(" INDEX ")) {
            assert!(s.contains("EXISTS mail."), "{s}");
            assert!(!s.contains(" ON mail."), "{s}");
        }
    }
}

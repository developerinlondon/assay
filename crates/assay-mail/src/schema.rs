//! Mail schema bootstrap and migration runner.
//!
//! PG: schema `mail`. SQLite: the engine ATTACHes `data/mail.db` AS `mail`
//! before [`migrate_sqlite`] runs. Every CREATE is `IF NOT EXISTS`, so
//! re-running on a migrated database is a no-op.
//!
//! Tables:
//! - `mail.messages`   one row per sent message (immutable after insert)
//! - `mail.deliveries` per-recipient state: unread, read, acked
//! - `mail.audit`      who did what, including denied sends

pub const MODULE_NAME: &str = "mail";

pub const MIGRATION_VERSION: i32 = 1;

pub const PG_DDL_PACKS: &[&str] = &[PG_DDL_V1];

pub const PG_DDL_V1: &str = r#"
CREATE SCHEMA IF NOT EXISTS mail;

CREATE TABLE IF NOT EXISTS mail.messages (
    id                  TEXT PRIMARY KEY,
    tenant_id           TEXT NOT NULL,
    sender_did          TEXT NOT NULL,
    recipient_did       TEXT NOT NULL,
    recipient_tenant_id TEXT NOT NULL,
    thread_id           TEXT NOT NULL,
    in_reply_to         TEXT,
    kind                TEXT NOT NULL CHECK (kind IN ('message', 'task', 'notification', 'approval')),
    subject             TEXT NOT NULL DEFAULT '',
    body                TEXT NOT NULL,
    body_format         TEXT NOT NULL DEFAULT 'text',
    idempotency_key     TEXT,
    hop_count           INTEGER NOT NULL DEFAULT 0,
    expires_at          DOUBLE PRECISION,
    created_at          DOUBLE PRECISION NOT NULL,
    UNIQUE (sender_did, idempotency_key)
);
CREATE INDEX IF NOT EXISTS idx_mail_messages_thread
    ON mail.messages (thread_id, id);
CREATE INDEX IF NOT EXISTS idx_mail_messages_pair
    ON mail.messages (sender_did, recipient_did, created_at);

CREATE TABLE IF NOT EXISTS mail.deliveries (
    message_id    TEXT NOT NULL REFERENCES mail.messages (id) ON DELETE CASCADE,
    recipient_did TEXT NOT NULL,
    state         TEXT NOT NULL DEFAULT 'unread' CHECK (state IN ('unread', 'read', 'acked')),
    read_at       DOUBLE PRECISION,
    acked_at      DOUBLE PRECISION,
    created_at    DOUBLE PRECISION NOT NULL,
    rank          INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (message_id, recipient_did)
);
CREATE INDEX IF NOT EXISTS idx_mail_deliveries_inbox
    ON mail.deliveries (recipient_did, rank, message_id DESC);

CREATE TABLE IF NOT EXISTS mail.audit (
    id         TEXT PRIMARY KEY,
    ts         DOUBLE PRECISION NOT NULL,
    actor_did  TEXT NOT NULL,
    action     TEXT NOT NULL,
    message_id TEXT,
    detail     TEXT NOT NULL DEFAULT '{}',
    count      INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX IF NOT EXISTS idx_mail_audit_message
    ON mail.audit (message_id);
CREATE INDEX IF NOT EXISTS idx_mail_audit_ts
    ON mail.audit (ts);
CREATE INDEX IF NOT EXISTS idx_mail_messages_expiry
    ON mail.messages (expires_at);
"#;

/// SQLite statements, applied in order. Index names carry the attached
/// database prefix (`mail.idx_…`); the table after `ON` is unqualified, which
/// is how SQLite resolves it against that database.
pub const SQLITE_DDL_V1: &[(&str, &str)] = &[
    (
        "messages",
        "CREATE TABLE IF NOT EXISTS mail.messages (
            id                  TEXT PRIMARY KEY,
            tenant_id           TEXT NOT NULL,
            sender_did          TEXT NOT NULL,
            recipient_did       TEXT NOT NULL,
            recipient_tenant_id TEXT NOT NULL,
            thread_id           TEXT NOT NULL,
            in_reply_to         TEXT,
            kind                TEXT NOT NULL CHECK (kind IN ('message', 'task', 'notification', 'approval')),
            subject             TEXT NOT NULL DEFAULT '',
            body                TEXT NOT NULL,
            body_format         TEXT NOT NULL DEFAULT 'text',
            idempotency_key     TEXT,
            hop_count           INTEGER NOT NULL DEFAULT 0,
            expires_at          REAL,
            created_at          REAL NOT NULL,
            UNIQUE (sender_did, idempotency_key)
        )",
    ),
    (
        "idx_messages_thread",
        "CREATE INDEX IF NOT EXISTS mail.idx_mail_messages_thread ON messages (thread_id, id)",
    ),
    (
        "idx_messages_pair",
        "CREATE INDEX IF NOT EXISTS mail.idx_mail_messages_pair \
         ON messages (sender_did, recipient_did, created_at)",
    ),
    (
        "deliveries",
        "CREATE TABLE IF NOT EXISTS mail.deliveries (
            message_id    TEXT NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
            recipient_did TEXT NOT NULL,
            state         TEXT NOT NULL DEFAULT 'unread' CHECK (state IN ('unread', 'read', 'acked')),
            read_at       REAL,
            acked_at      REAL,
            created_at    REAL NOT NULL,
            rank          INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (message_id, recipient_did)
        )",
    ),
    (
        "idx_deliveries_inbox",
        "CREATE INDEX IF NOT EXISTS mail.idx_mail_deliveries_inbox \
         ON deliveries (recipient_did, rank, message_id DESC)",
    ),
    (
        "audit",
        "CREATE TABLE IF NOT EXISTS mail.audit (
            id         TEXT PRIMARY KEY,
            ts         REAL NOT NULL,
            actor_did  TEXT NOT NULL,
            action     TEXT NOT NULL,
            message_id TEXT,
            detail     TEXT NOT NULL DEFAULT '{}',
            count      INTEGER NOT NULL DEFAULT 1
        )",
    ),
    (
        "idx_audit_message",
        "CREATE INDEX IF NOT EXISTS mail.idx_mail_audit_message ON audit (message_id)",
    ),
    (
        "idx_audit_ts",
        "CREATE INDEX IF NOT EXISTS mail.idx_mail_audit_ts ON audit (ts)",
    ),
    (
        "idx_messages_expiry",
        "CREATE INDEX IF NOT EXISTS mail.idx_mail_messages_expiry ON messages (expires_at)",
    ),
];

#[cfg(feature = "backend-postgres")]
pub async fn migrate_postgres(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    use anyhow::Context;
    let mut tx = pool.begin().await.context("begin mail migrate tx")?;
    assay_domain::engine::acquire_schema_lock(&mut tx)
        .await
        .context("acquire schema migration advisory lock")?;
    for ddl in PG_DDL_PACKS {
        for stmt in split_pg_statements(ddl) {
            sqlx::query(&stmt)
                .execute(&mut *tx)
                .await
                .with_context(|| format!("mail pg migrate: {}", first_line(&stmt)))?;
        }
    }
    sqlx::query(
        "INSERT INTO engine.migrations (module, version) VALUES ($1, $2) \
         ON CONFLICT DO NOTHING",
    )
    .bind(MODULE_NAME)
    .bind(MIGRATION_VERSION)
    .execute(&mut *tx)
    .await
    .context("record mail migration in engine.migrations")?;
    tx.commit().await.context("commit mail migrate tx")?;
    Ok(())
}

#[cfg(feature = "backend-sqlite")]
pub async fn migrate_sqlite(pool: &sqlx::SqlitePool) -> anyhow::Result<()> {
    use anyhow::Context;
    for (label, stmt) in SQLITE_DDL_V1 {
        sqlx::query(stmt)
            .execute(pool)
            .await
            .with_context(|| format!("mail sqlite migrate: {label}"))?;
    }
    sqlx::query("INSERT OR IGNORE INTO engine.migrations (module, version) VALUES (?, ?)")
        .bind(MODULE_NAME)
        .bind(MIGRATION_VERSION)
        .execute(pool)
        .await
        .context("record mail migration in engine.migrations")?;
    Ok(())
}

/// Split a PG DDL chunk into statements, dropping comment-only lines first so
/// a `;` inside a comment cannot fragment a real statement.
#[cfg(any(test, feature = "backend-postgres"))]
fn split_pg_statements(ddl: &str) -> Vec<String> {
    let cleaned: String = ddl
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    cleaned
        .split(';')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(feature = "backend-postgres")]
fn first_line(stmt: &str) -> String {
    stmt.lines()
        .next()
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_name_is_stable() {
        // Doubles as the PG schema name, the SQLite ATTACH alias and the
        // `engine.migrations.module` key; renaming it strands existing data.
        assert_eq!(MODULE_NAME, "mail");
    }

    #[test]
    fn pg_index_names_are_never_schema_qualified() {
        // Postgres rejects `CREATE INDEX mail.name ...` with a syntax error and
        // the engine then refuses to boot; the index lands in its table's
        // schema, so the name must be bare.
        for (pack, ddl) in PG_DDL_PACKS.iter().enumerate() {
            for line in ddl.lines() {
                let upper = line.trim_start().to_ascii_uppercase();
                let Some(rest) = upper
                    .strip_prefix("CREATE UNIQUE INDEX ")
                    .or_else(|| upper.strip_prefix("CREATE INDEX "))
                else {
                    continue;
                };
                let name = rest
                    .trim_start_matches("IF NOT EXISTS ")
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                assert!(
                    !name.contains('.'),
                    "PG_DDL_V{} has a schema-qualified index name: {line}",
                    pack + 1
                );
            }
        }
    }

    #[test]
    fn pg_ddl_v1_splits_into_every_table_and_index() {
        let stmts = split_pg_statements(PG_DDL_V1);
        assert!(stmts[0].starts_with("CREATE SCHEMA"));
        for table in ["mail.messages", "mail.deliveries", "mail.audit"] {
            assert!(
                stmts
                    .iter()
                    .any(|s| s.starts_with("CREATE TABLE") && s.contains(table)),
                "missing table {table}"
            );
        }
        assert_eq!(
            stmts
                .iter()
                .filter(|s| s.starts_with("CREATE INDEX"))
                .count(),
            6
        );
    }

    #[test]
    fn pg_ddl_declares_the_same_tables_as_sqlite() {
        for (_, stmt) in SQLITE_DDL_V1.iter().filter(|(l, _)| !l.starts_with("idx_")) {
            let table = stmt
                .split("IF NOT EXISTS ")
                .nth(1)
                .and_then(|s| s.split_whitespace().next())
                .expect("table name");
            assert!(PG_DDL_V1.contains(table), "PG DDL is missing {table}");
        }
    }
}

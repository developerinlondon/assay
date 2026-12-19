//! Mail schema bootstrap and migration runner.
//!
//! PG: schema `mail`. SQLite: the engine ATTACHes `data/mail.db` AS `mail`
//! before [`migrate_sqlite`] runs. Every CREATE is `IF NOT EXISTS`, so
//! re-running on a migrated database is a no-op.
//!
//! V1: `messages` (immutable after insert), `deliveries` (the recipient's
//! read state), `audit`. V2 adds A2A content and delivery: `parts`, `blobs`,
//! `tasks`, `message_refs`, `endpoints`, `push_configs`, `delivery_jobs`,
//! and backfills parts, tasks and refs for V1 messages. No V1 table is
//! altered: SQLite cannot widen a CHECK without rebuilding the table.
//! V3 adds the delivery claim index; V4 (large files) lives in
//! [`crate::schema_v4`]. V5 adds the CloudEvents mode and per-side delete
//! markers. V6 (delivery modes, wake) lives in [`crate::schema_v6`], V7 (the
//! DID domain move) in [`crate::schema_v7`].

pub const MODULE_NAME: &str = "mail";

pub const MIGRATION_VERSION: i32 = crate::schema_v7::MAIL_DID_DOMAIN_VERSION;

pub const PG_DDL_PACKS: &[&str] = &[
    PG_DDL_V1,
    PG_DDL_V2,
    PG_DDL_V3,
    crate::schema_v4::PG_DDL_V4,
    PG_DDL_V5,
    crate::schema_v6::PG_DDL_V6,
];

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

pub const PG_DDL_V2: &str = r#"
CREATE TABLE IF NOT EXISTS mail.parts (
    message_id    TEXT NOT NULL REFERENCES mail.messages (id) ON DELETE CASCADE,
    idx           INTEGER NOT NULL,
    kind          TEXT NOT NULL CHECK (kind IN ('text', 'raw', 'url', 'data')),
    text          TEXT,
    data_json     TEXT,
    raw           BYTEA,
    url           TEXT,
    blob_id       TEXT,
    media_type    TEXT,
    filename      TEXT,
    size_bytes    BIGINT NOT NULL DEFAULT 0,
    sha256        TEXT,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY (message_id, idx)
);
CREATE INDEX IF NOT EXISTS idx_mail_parts_blob ON mail.parts (blob_id);

CREATE TABLE IF NOT EXISTS mail.blobs (
    id           TEXT PRIMARY KEY,
    tenant_id    TEXT NOT NULL,
    uploader_did TEXT NOT NULL,
    sha256       TEXT NOT NULL,
    size_bytes   BIGINT NOT NULL,
    media_type   TEXT NOT NULL,
    filename     TEXT,
    content      BYTEA NOT NULL,
    created_at   DOUBLE PRECISION NOT NULL,
    expires_at   DOUBLE PRECISION NOT NULL,
    storage      TEXT NOT NULL DEFAULT 'db'
);
CREATE INDEX IF NOT EXISTS idx_mail_blobs_tenant ON mail.blobs (tenant_id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_mail_blobs_dedupe ON mail.blobs (uploader_did, sha256)
    WHERE storage = 'db';

CREATE TABLE IF NOT EXISTS mail.tasks (
    id             TEXT PRIMARY KEY REFERENCES mail.messages (id) ON DELETE CASCADE,
    state          TEXT NOT NULL CHECK (state IN ('submitted', 'working', 'completed', 'failed',
                       'canceled', 'input_required', 'rejected', 'auth_required')),
    status_message TEXT,
    status_reason  TEXT,
    updated_at     DOUBLE PRECISION NOT NULL
);

CREATE TABLE IF NOT EXISTS mail.message_refs (
    message_id  TEXT PRIMARY KEY REFERENCES mail.messages (id) ON DELETE CASCADE,
    sender_did  TEXT NOT NULL,
    message_ref TEXT NOT NULL,
    task_id     TEXT NOT NULL,
    UNIQUE (sender_did, message_ref)
);
CREATE INDEX IF NOT EXISTS idx_mail_message_refs_task ON mail.message_refs (task_id);

CREATE TABLE IF NOT EXISTS mail.endpoints (
    id            TEXT PRIMARY KEY,
    did           TEXT NOT NULL UNIQUE,
    tenant_id     TEXT NOT NULL,
    kind          TEXT NOT NULL CHECK (kind IN ('a2a', 'webhook')),
    url           TEXT NOT NULL,
    secret_enc    TEXT NOT NULL,
    auth_scheme   TEXT,
    auth_enc      TEXT,
    created_by    TEXT NOT NULL,
    created_at    DOUBLE PRECISION NOT NULL,
    updated_at    DOUBLE PRECISION NOT NULL,
    last_ok_at    DOUBLE PRECISION,
    last_error_at DOUBLE PRECISION,
    last_error    TEXT
);

CREATE TABLE IF NOT EXISTS mail.push_configs (
    id          TEXT PRIMARY KEY,
    task_id     TEXT NOT NULL REFERENCES mail.messages (id) ON DELETE CASCADE,
    owner_did   TEXT NOT NULL,
    url         TEXT NOT NULL,
    token_enc   TEXT,
    auth_scheme TEXT,
    auth_enc    TEXT,
    secret_enc  TEXT NOT NULL,
    created_at  DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_mail_push_configs_task ON mail.push_configs (task_id);

CREATE TABLE IF NOT EXISTS mail.delivery_jobs (
    id              TEXT PRIMARY KEY,
    seq             INTEGER NOT NULL DEFAULT 1,
    target          TEXT NOT NULL,
    event           TEXT NOT NULL,
    message_id      TEXT NOT NULL,
    state           TEXT NOT NULL CHECK (state IN ('pending', 'delivered', 'dead')),
    attempts        INTEGER NOT NULL DEFAULT 0,
    next_attempt_at DOUBLE PRECISION NOT NULL,
    locked_until    DOUBLE PRECISION,
    last_status     INTEGER,
    last_error      TEXT,
    created_at      DOUBLE PRECISION NOT NULL,
    updated_at      DOUBLE PRECISION NOT NULL,
    UNIQUE (target, message_id, event)
);
CREATE INDEX IF NOT EXISTS idx_mail_delivery_jobs_due ON mail.delivery_jobs (state, next_attempt_at);

INSERT INTO mail.parts (message_id, idx, kind, text, media_type, size_bytes, metadata_json)
SELECT m.id, 0, 'text', m.body,
       CASE m.body_format WHEN 'markdown' THEN 'text/markdown'
                          WHEN 'json' THEN 'application/json' ELSE 'text/plain' END,
       octet_length(m.body), '{}'
FROM mail.messages m
WHERE NOT EXISTS (SELECT 1 FROM mail.parts p WHERE p.message_id = m.id);

INSERT INTO mail.message_refs (message_id, sender_did, message_ref, task_id)
SELECT m.id, m.sender_did, m.id, m.thread_id
FROM mail.messages m
WHERE NOT EXISTS (SELECT 1 FROM mail.message_refs r WHERE r.message_id = m.id);

INSERT INTO mail.tasks (id, state, updated_at)
SELECT m.id,
       CASE d.state WHEN 'acked' THEN 'completed' WHEN 'read' THEN 'working' ELSE 'submitted' END,
       m.created_at
FROM mail.messages m
JOIN mail.deliveries d ON d.message_id = m.id AND d.recipient_did = m.recipient_did
WHERE m.in_reply_to IS NULL
  AND NOT EXISTS (SELECT 1 FROM mail.tasks t WHERE t.id = m.id);
"#;

/// V3: the delivery claim reads each target's latest attempt.
pub const PG_DDL_V3: &str = r#"
CREATE INDEX IF NOT EXISTS idx_mail_delivery_jobs_target_updated
    ON mail.delivery_jobs (target, updated_at);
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

/// SQLite V2, applied after V1; same tables and backfill as [`PG_DDL_V2`].
pub const SQLITE_DDL_V2: &[(&str, &str)] = &[
    (
        "parts",
        "CREATE TABLE IF NOT EXISTS mail.parts (
    message_id    TEXT NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    idx           INTEGER NOT NULL,
    kind          TEXT NOT NULL CHECK (kind IN ('text', 'raw', 'url', 'data')),
    text          TEXT,
    data_json     TEXT,
    raw           BLOB,
    url           TEXT,
    blob_id       TEXT,
    media_type    TEXT,
    filename      TEXT,
    size_bytes    INTEGER NOT NULL DEFAULT 0,
    sha256        TEXT,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    PRIMARY KEY (message_id, idx)
)",
    ),
    (
        "idx_parts_blob",
        "CREATE INDEX IF NOT EXISTS mail.idx_mail_parts_blob ON parts (blob_id)",
    ),
    (
        "blobs",
        "CREATE TABLE IF NOT EXISTS mail.blobs (
    id           TEXT PRIMARY KEY,
    tenant_id    TEXT NOT NULL,
    uploader_did TEXT NOT NULL,
    sha256       TEXT NOT NULL,
    size_bytes   INTEGER NOT NULL,
    media_type   TEXT NOT NULL,
    filename     TEXT,
    content      BLOB NOT NULL,
    created_at   REAL NOT NULL,
    expires_at   REAL NOT NULL,
    storage      TEXT NOT NULL DEFAULT 'db'
)",
    ),
    (
        "idx_blobs_tenant",
        "CREATE INDEX IF NOT EXISTS mail.idx_mail_blobs_tenant ON blobs (tenant_id)",
    ),
    (
        "idx_blobs_dedupe",
        "CREATE UNIQUE INDEX IF NOT EXISTS mail.idx_mail_blobs_dedupe ON blobs (uploader_did, sha256) \
         WHERE storage = 'db'",
    ),
    (
        "tasks",
        "CREATE TABLE IF NOT EXISTS mail.tasks (
    id             TEXT PRIMARY KEY REFERENCES messages (id) ON DELETE CASCADE,
    state          TEXT NOT NULL CHECK (state IN ('submitted', 'working', 'completed', 'failed',
                       'canceled', 'input_required', 'rejected', 'auth_required')),
    status_message TEXT,
    status_reason  TEXT,
    updated_at     REAL NOT NULL
)",
    ),
    (
        "message_refs",
        "CREATE TABLE IF NOT EXISTS mail.message_refs (
    message_id  TEXT PRIMARY KEY REFERENCES messages (id) ON DELETE CASCADE,
    sender_did  TEXT NOT NULL,
    message_ref TEXT NOT NULL,
    task_id     TEXT NOT NULL,
    UNIQUE (sender_did, message_ref)
)",
    ),
    (
        "idx_message_refs_task",
        "CREATE INDEX IF NOT EXISTS mail.idx_mail_message_refs_task ON message_refs (task_id)",
    ),
    (
        "endpoints",
        "CREATE TABLE IF NOT EXISTS mail.endpoints (
    id            TEXT PRIMARY KEY,
    did           TEXT NOT NULL UNIQUE,
    tenant_id     TEXT NOT NULL,
    kind          TEXT NOT NULL CHECK (kind IN ('a2a', 'webhook')),
    url           TEXT NOT NULL,
    secret_enc    TEXT NOT NULL,
    auth_scheme   TEXT,
    auth_enc      TEXT,
    created_by    TEXT NOT NULL,
    created_at    REAL NOT NULL,
    updated_at    REAL NOT NULL,
    last_ok_at    REAL,
    last_error_at REAL,
    last_error    TEXT
)",
    ),
    (
        "push_configs",
        "CREATE TABLE IF NOT EXISTS mail.push_configs (
    id          TEXT PRIMARY KEY,
    task_id     TEXT NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    owner_did   TEXT NOT NULL,
    url         TEXT NOT NULL,
    token_enc   TEXT,
    auth_scheme TEXT,
    auth_enc    TEXT,
    secret_enc  TEXT NOT NULL,
    created_at  REAL NOT NULL
)",
    ),
    (
        "idx_push_configs_task",
        "CREATE INDEX IF NOT EXISTS mail.idx_mail_push_configs_task ON push_configs (task_id)",
    ),
    (
        "delivery_jobs",
        "CREATE TABLE IF NOT EXISTS mail.delivery_jobs (
    id              TEXT PRIMARY KEY,
    seq             INTEGER NOT NULL DEFAULT 1,
    target          TEXT NOT NULL,
    event           TEXT NOT NULL,
    message_id      TEXT NOT NULL,
    state           TEXT NOT NULL CHECK (state IN ('pending', 'delivered', 'dead')),
    attempts        INTEGER NOT NULL DEFAULT 0,
    next_attempt_at REAL NOT NULL,
    locked_until    REAL,
    last_status     INTEGER,
    last_error      TEXT,
    created_at      REAL NOT NULL,
    updated_at      REAL NOT NULL,
    UNIQUE (target, message_id, event)
)",
    ),
    (
        "idx_delivery_jobs_due",
        "CREATE INDEX IF NOT EXISTS mail.idx_mail_delivery_jobs_due ON delivery_jobs (state, next_attempt_at)",
    ),
    (
        "backfill_parts",
        "INSERT INTO mail.parts (message_id, idx, kind, text, media_type, size_bytes, metadata_json)
SELECT m.id, 0, 'text', m.body,
       CASE m.body_format WHEN 'markdown' THEN 'text/markdown'
                          WHEN 'json' THEN 'application/json' ELSE 'text/plain' END,
       LENGTH(CAST(m.body AS BLOB)), '{}'
FROM mail.messages m
WHERE NOT EXISTS (SELECT 1 FROM mail.parts p WHERE p.message_id = m.id)",
    ),
    (
        "backfill_message_refs",
        "INSERT INTO mail.message_refs (message_id, sender_did, message_ref, task_id)
SELECT m.id, m.sender_did, m.id, m.thread_id
FROM mail.messages m
WHERE NOT EXISTS (SELECT 1 FROM mail.message_refs r WHERE r.message_id = m.id)",
    ),
    (
        "backfill_tasks",
        "INSERT INTO mail.tasks (id, state, updated_at)
SELECT m.id,
       CASE d.state WHEN 'acked' THEN 'completed' WHEN 'read' THEN 'working' ELSE 'submitted' END,
       m.created_at
FROM mail.messages m
JOIN mail.deliveries d ON d.message_id = m.id AND d.recipient_did = m.recipient_did
WHERE m.in_reply_to IS NULL
  AND NOT EXISTS (SELECT 1 FROM mail.tasks t WHERE t.id = m.id)",
    ),
];

/// SQLite packs in order; the index is the version minus one.
/// SQLite V3, as [`PG_DDL_V3`].
pub const SQLITE_DDL_V3: &[(&str, &str)] = &[(
    "idx_delivery_jobs_target_updated",
    "CREATE INDEX IF NOT EXISTS mail.idx_mail_delivery_jobs_target_updated \
     ON delivery_jobs (target, updated_at)",
)];

/// V5: CloudEvents content mode per endpoint; per-side delete markers and
/// the purge stamp on messages.
pub const PG_DDL_V5: &str =
    "ALTER TABLE mail.endpoints ADD COLUMN IF NOT EXISTS ce_mode TEXT NOT NULL \
    DEFAULT 'structured' CHECK (ce_mode IN ('structured', 'binary'));
ALTER TABLE mail.messages
    ADD COLUMN IF NOT EXISTS sender_deleted_at DOUBLE PRECISION,
    ADD COLUMN IF NOT EXISTS sender_deleted_by TEXT,
    ADD COLUMN IF NOT EXISTS recipient_deleted_at DOUBLE PRECISION,
    ADD COLUMN IF NOT EXISTS recipient_deleted_by TEXT,
    ADD COLUMN IF NOT EXISTS purged_at DOUBLE PRECISION;";

/// SQLite V5, as [`PG_DDL_V5`]; the runner tolerates the column existing.
pub const SQLITE_DDL_V5: &[(&str, &str)] = &[
    (
        "endpoints_ce_mode",
        "ALTER TABLE mail.endpoints ADD COLUMN ce_mode TEXT NOT NULL DEFAULT 'structured' \
         CHECK (ce_mode IN ('structured', 'binary'))",
    ),
    (
        "messages_sender_deleted_at",
        "ALTER TABLE mail.messages ADD COLUMN sender_deleted_at REAL",
    ),
    (
        "messages_sender_deleted_by",
        "ALTER TABLE mail.messages ADD COLUMN sender_deleted_by TEXT",
    ),
    (
        "messages_recipient_deleted_at",
        "ALTER TABLE mail.messages ADD COLUMN recipient_deleted_at REAL",
    ),
    (
        "messages_recipient_deleted_by",
        "ALTER TABLE mail.messages ADD COLUMN recipient_deleted_by TEXT",
    ),
    (
        "messages_purged_at",
        "ALTER TABLE mail.messages ADD COLUMN purged_at REAL",
    ),
];

pub const SQLITE_DDL_PACKS: &[&[(&str, &str)]] = &[SQLITE_DDL_V1, SQLITE_DDL_V2, SQLITE_DDL_V3];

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
    let did_moved: i64 = sqlx::query_scalar(&crate::schema_v7::applied_query())
        .fetch_one(&mut *tx)
        .await
        .context("mail pg migrate: V7 applied")?;
    if did_moved == 0 {
        for stmt in crate::schema_v7::statements() {
            sqlx::query(&stmt)
                .execute(&mut *tx)
                .await
                .with_context(|| format!("mail pg migrate: {stmt}"))?;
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
    for (label, stmt) in SQLITE_DDL_PACKS.iter().flat_map(|pack| pack.iter()) {
        sqlx::query(stmt)
            .execute(pool)
            .await
            .with_context(|| format!("mail sqlite migrate: {label}"))?;
    }
    crate::schema_v4::migrate_sqlite_v4(pool).await?;
    for (label, stmt) in SQLITE_DDL_V5 {
        if let Err(e) = sqlx::query(stmt).execute(pool).await
            && !e.to_string().contains("duplicate column name")
        {
            return Err(anyhow::Error::new(e).context(format!("mail sqlite migrate: {label}")));
        }
    }
    crate::schema_v6::migrate_sqlite_v6(pool).await?;
    let did_moved: i64 = sqlx::query_scalar(&crate::schema_v7::applied_query())
        .fetch_one(pool)
        .await
        .context("mail sqlite migrate: V7 applied")?;
    if did_moved == 0 {
        for stmt in crate::schema_v7::statements() {
            sqlx::query(&stmt)
                .execute(pool)
                .await
                .with_context(|| format!("mail sqlite migrate: {stmt}"))?;
        }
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

    #[test]
    fn v2_declares_the_same_tables_on_both_backends() {
        let sqlite_tables: Vec<&str> = SQLITE_DDL_V2
            .iter()
            .filter(|(_, stmt)| stmt.starts_with("CREATE TABLE"))
            .map(|(label, _)| *label)
            .collect();
        assert_eq!(
            sqlite_tables,
            [
                "parts",
                "blobs",
                "tasks",
                "message_refs",
                "endpoints",
                "push_configs",
                "delivery_jobs"
            ]
        );
        for table in sqlite_tables {
            assert!(
                PG_DDL_V2.contains(&format!("CREATE TABLE IF NOT EXISTS mail.{table} (")),
                "PG V2 is missing {table}"
            );
        }
        // V4 to V7 run outside the SQLite packs, V7 outside the PG ones.
        assert_eq!(SQLITE_DDL_PACKS.len() as i32 + 4, MIGRATION_VERSION);
        assert_eq!(PG_DDL_PACKS.len() as i32 + 1, MIGRATION_VERSION);
    }

    #[test]
    fn v3_only_adds_the_claim_index() {
        let stmts = split_pg_statements(PG_DDL_V3);
        assert_eq!(stmts.len(), 1);
        assert!(
            stmts[0]
                .starts_with("CREATE INDEX IF NOT EXISTS idx_mail_delivery_jobs_target_updated")
        );
        assert!(SQLITE_DDL_V3[0].1.contains("(target, updated_at)"));
    }
}

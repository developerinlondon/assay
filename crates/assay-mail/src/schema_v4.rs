//! V4: large files and storage governance. Blob state and object keys,
//! multipart upload sessions, the verify queue, per-tenant and per-agent
//! usage with caps, settings, increase requests, the object-delete outbox,
//! tenant fences, the deployment marker, rate windows and alert state.
//! Usage counters are backfilled from `ready` blobs.

pub const PG_DDL_V4: &str = r#"
ALTER TABLE mail.blobs ADD COLUMN IF NOT EXISTS object_key TEXT;
ALTER TABLE mail.blobs ADD COLUMN IF NOT EXISTS state TEXT NOT NULL DEFAULT 'ready';
ALTER TABLE mail.blobs ADD COLUMN IF NOT EXISTS detected_type TEXT;
CREATE INDEX IF NOT EXISTS idx_mail_blobs_object_key ON mail.blobs (object_key);
CREATE INDEX IF NOT EXISTS idx_mail_blobs_uploader ON mail.blobs (uploader_did, id);

CREATE TABLE IF NOT EXISTS mail.uploads (
    id                TEXT PRIMARY KEY,
    tenant_id         TEXT NOT NULL,
    uploader_did      TEXT NOT NULL,
    state             TEXT NOT NULL,
    size_bytes        BIGINT NOT NULL,
    sha256            TEXT NOT NULL,
    media_type        TEXT NOT NULL,
    filename          TEXT,
    part_size         BIGINT NOT NULL,
    part_count        INTEGER NOT NULL,
    object_key        TEXT NOT NULL,
    s3_upload_id      TEXT NOT NULL,
    budget_window     DOUBLE PRECISION NOT NULL,
    created_at        DOUBLE PRECISION NOT NULL,
    updated_at        DOUBLE PRECISION NOT NULL,
    expires_at        DOUBLE PRECISION NOT NULL,
    last_listparts_at DOUBLE PRECISION NOT NULL DEFAULT 0,
    error             TEXT
);
CREATE INDEX IF NOT EXISTS idx_mail_uploads_state ON mail.uploads (state, updated_at);
CREATE INDEX IF NOT EXISTS idx_mail_uploads_uploader ON mail.uploads (uploader_did, state);
CREATE INDEX IF NOT EXISTS idx_mail_uploads_tenant ON mail.uploads (tenant_id, state);
CREATE INDEX IF NOT EXISTS idx_mail_uploads_object_key ON mail.uploads (object_key);

CREATE TABLE IF NOT EXISTS mail.verify_jobs (
    upload_id   TEXT PRIMARY KEY REFERENCES mail.uploads (id) ON DELETE CASCADE,
    tenant_id   TEXT NOT NULL,
    attempts    INTEGER NOT NULL DEFAULT 0,
    next_at     DOUBLE PRECISION NOT NULL,
    lease_owner TEXT,
    lease_until DOUBLE PRECISION NOT NULL DEFAULT 0,
    stalled     INTEGER NOT NULL DEFAULT 0,
    last_error  TEXT
);

CREATE TABLE IF NOT EXISTS mail.verify_tenant_cursor (
    tenant_id       TEXT PRIMARY KEY,
    last_claimed_at DOUBLE PRECISION NOT NULL
);

CREATE TABLE IF NOT EXISTS mail.tenant_file_usage (
    tenant_id      TEXT PRIMARY KEY,
    db_bytes       BIGINT NOT NULL DEFAULT 0,
    db_files       BIGINT NOT NULL DEFAULT 0,
    s3_bytes       BIGINT NOT NULL DEFAULT 0,
    s3_files       BIGINT NOT NULL DEFAULT 0,
    reserved_bytes BIGINT NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS mail.agent_file_usage (
    tenant_id      TEXT NOT NULL,
    did            TEXT NOT NULL,
    db_bytes       BIGINT NOT NULL DEFAULT 0,
    db_files       BIGINT NOT NULL DEFAULT 0,
    s3_bytes       BIGINT NOT NULL DEFAULT 0,
    s3_files       BIGINT NOT NULL DEFAULT 0,
    reserved_bytes BIGINT NOT NULL DEFAULT 0,
    cap_bytes      BIGINT,
    last_upload_at DOUBLE PRECISION,
    PRIMARY KEY (tenant_id, did)
);

CREATE TABLE IF NOT EXISTS mail.tenant_file_settings (
    tenant_id               TEXT PRIMARY KEY,
    max_file_bytes          BIGINT,
    quota_bytes             BIGINT,
    default_agent_cap_bytes BIGINT,
    updated_by              TEXT NOT NULL,
    updated_at              DOUBLE PRECISION NOT NULL
);

CREATE TABLE IF NOT EXISTS mail.storage_requests (
    id                  TEXT PRIMARY KEY,
    tenant_id           TEXT NOT NULL,
    did                 TEXT NOT NULL,
    current_cap_bytes   BIGINT,
    requested_cap_bytes BIGINT NOT NULL,
    reason              TEXT NOT NULL,
    state               TEXT NOT NULL,
    decided_by          TEXT,
    decided_cap_bytes   BIGINT,
    decided_at          DOUBLE PRECISION,
    created_at          DOUBLE PRECISION NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS uq_storage_requests_pending ON mail.storage_requests (did)
    WHERE state = 'pending';
CREATE INDEX IF NOT EXISTS idx_mail_storage_requests_tenant ON mail.storage_requests (tenant_id, created_at);

CREATE TABLE IF NOT EXISTS mail.object_deletes (
    id       TEXT PRIMARY KEY,
    kind     TEXT NOT NULL CHECK (kind IN ('key', 'prefix')),
    target   TEXT NOT NULL,
    reason   TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_at  DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_mail_object_deletes_next ON mail.object_deletes (next_at);

CREATE TABLE IF NOT EXISTS mail.tenant_fences (
    tenant_id TEXT PRIMARY KEY,
    fenced_at DOUBLE PRECISION NOT NULL
);

CREATE TABLE IF NOT EXISTS mail.files_deployment (
    prefix     TEXT PRIMARY KEY,
    marker_id  TEXT NOT NULL,
    created_at DOUBLE PRECISION NOT NULL
);

CREATE TABLE IF NOT EXISTS mail.file_rate (
    key          TEXT NOT NULL,
    window_start DOUBLE PRECISION NOT NULL,
    amount       BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (key, window_start)
);

CREATE TABLE IF NOT EXISTS mail.file_alert_state (
    scope_key  TEXT PRIMARY KEY,
    level      INTEGER NOT NULL,
    updated_at DOUBLE PRECISION NOT NULL
);

INSERT INTO mail.tenant_file_usage (tenant_id, db_bytes, db_files, s3_bytes, s3_files)
SELECT tenant_id,
       SUM(CASE WHEN storage = 'db' THEN size_bytes ELSE 0 END),
       SUM(CASE WHEN storage = 'db' THEN 1 ELSE 0 END),
       SUM(CASE WHEN storage = 's3' THEN size_bytes ELSE 0 END),
       SUM(CASE WHEN storage = 's3' THEN 1 ELSE 0 END)
FROM mail.blobs WHERE state = 'ready' GROUP BY tenant_id
ON CONFLICT DO NOTHING;

INSERT INTO mail.agent_file_usage (tenant_id, did, db_bytes, db_files, s3_bytes, s3_files)
SELECT tenant_id, uploader_did,
       SUM(CASE WHEN storage = 'db' THEN size_bytes ELSE 0 END),
       SUM(CASE WHEN storage = 'db' THEN 1 ELSE 0 END),
       SUM(CASE WHEN storage = 's3' THEN size_bytes ELSE 0 END),
       SUM(CASE WHEN storage = 's3' THEN 1 ELSE 0 END)
FROM mail.blobs WHERE state = 'ready' GROUP BY tenant_id, uploader_did
ON CONFLICT DO NOTHING;
"#;

/// Columns V4 adds to `mail.blobs`. SQLite has no `ADD COLUMN IF NOT
/// EXISTS`, so the runner adds each one only when `table_info` lacks it.
pub const SQLITE_V4_BLOB_COLUMNS: &[(&str, &str)] = &[
    (
        "object_key",
        "ALTER TABLE mail.blobs ADD COLUMN object_key TEXT",
    ),
    (
        "state",
        "ALTER TABLE mail.blobs ADD COLUMN state TEXT NOT NULL DEFAULT 'ready'",
    ),
    (
        "detected_type",
        "ALTER TABLE mail.blobs ADD COLUMN detected_type TEXT",
    ),
];

/// SQLite V4 statements after the column adds: the PG pack with SQLite
/// types and `mail.`-qualified index names.
pub fn sqlite_ddl_v4() -> Vec<String> {
    split(PG_DDL_V4)
        .into_iter()
        .filter(|s| !s.starts_with("ALTER TABLE"))
        .map(|s| {
            let s = s
                .replace("DOUBLE PRECISION", "REAL")
                .replace("BIGINT", "INTEGER")
                .replace("REFERENCES mail.", "REFERENCES ");
            qualify_sqlite_index(&s)
        })
        .collect()
}

/// SQLite names an attached database's index as `mail.idx ON table`.
pub(crate) fn qualify_sqlite_index(stmt: &str) -> String {
    for head in [
        "CREATE UNIQUE INDEX IF NOT EXISTS ",
        "CREATE INDEX IF NOT EXISTS ",
    ] {
        if let Some(rest) = stmt.strip_prefix(head) {
            return format!("{head}mail.{}", rest.replacen(" ON mail.", " ON ", 1));
        }
    }
    stmt.to_string()
}

pub(crate) fn split(ddl: &str) -> Vec<String> {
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

#[cfg(feature = "backend-sqlite")]
pub async fn migrate_sqlite_v4(pool: &sqlx::SqlitePool) -> anyhow::Result<()> {
    use anyhow::Context;
    for (column, stmt) in SQLITE_V4_BLOB_COLUMNS {
        let (present,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM pragma_table_info('blobs', 'mail') WHERE name = ?1",
        )
        .bind(column)
        .fetch_one(pool)
        .await
        .context("mail sqlite v4: table_info")?;
        if present == 0 {
            sqlx::query(stmt)
                .execute(pool)
                .await
                .with_context(|| format!("mail sqlite v4: add blobs.{column}"))?;
        }
    }
    for stmt in sqlite_ddl_v4() {
        sqlx::query(&stmt)
            .execute(pool)
            .await
            .with_context(|| format!("mail sqlite v4: {}", stmt.lines().next().unwrap_or("")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_v4_qualifies_indexes_and_maps_types() {
        let stmts = sqlite_ddl_v4();
        assert!(stmts.iter().all(|s| !s.contains("DOUBLE PRECISION")));
        let idx: Vec<&String> = stmts.iter().filter(|s| s.contains(" INDEX ")).collect();
        assert!(!idx.is_empty());
        for s in idx {
            assert!(s.contains("EXISTS mail."), "{s}");
            assert!(!s.contains(" ON mail."), "{s}");
        }
    }

    #[test]
    fn backfill_counts_only_ready_rows() {
        let backfills: Vec<String> = split(PG_DDL_V4)
            .into_iter()
            .filter(|s| s.starts_with("INSERT INTO"))
            .collect();
        assert_eq!(backfills.len(), 2);
        for b in backfills {
            assert!(b.contains("WHERE state = 'ready'"), "{b}");
        }
    }
}

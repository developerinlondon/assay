//! Auth V22: agent persona and icon; audit chain, retention and sink;
//! agent removal, account deletion and audit erasure.

#[cfg(any(feature = "backend-postgres", test))]
pub(crate) const PG_DDL_V22: &str = r#"
ALTER TABLE auth.agent_profiles
    ADD COLUMN IF NOT EXISTS persona_public JSONB NOT NULL DEFAULT '{}'::jsonb,
    ADD COLUMN IF NOT EXISTS persona_private JSONB NOT NULL DEFAULT '{}'::jsonb,
    ADD COLUMN IF NOT EXISTS icon BYTEA,
    ADD COLUMN IF NOT EXISTS icon_type TEXT;
ALTER TABLE auth.tenant_audit ADD COLUMN IF NOT EXISTS source TEXT;
ALTER TABLE auth.tenant_invites ADD COLUMN IF NOT EXISTS email TEXT;
ALTER TABLE auth.passkeys ADD COLUMN IF NOT EXISTS last_used_at DOUBLE PRECISION;
ALTER TABLE auth.zanzibar_tuples ADD COLUMN IF NOT EXISTS expires_at DOUBLE PRECISION;
CREATE INDEX IF NOT EXISTS idx_auth_zanzibar_tuples_expiry
    ON auth.zanzibar_tuples (expires_at) WHERE expires_at IS NOT NULL;
CREATE TABLE IF NOT EXISTS auth.tenant_audit_head (
    tenant_id   TEXT PRIMARY KEY,
    seq         BIGINT NOT NULL,
    hash        TEXT NOT NULL,
    chain_start DOUBLE PRECISION NOT NULL,
    anchor_seq  BIGINT NOT NULL,
    anchor_hash TEXT NOT NULL,
    dropped     BIGINT NOT NULL,
    updated_at  DOUBLE PRECISION NOT NULL
);
CREATE TABLE IF NOT EXISTS auth.audit_settings (
    tenant_id      TEXT PRIMARY KEY,
    retention_days BIGINT NOT NULL,
    pending_days   BIGINT,
    pending_at     DOUBLE PRECISION,
    updated_at     DOUBLE PRECISION NOT NULL
);
CREATE TABLE IF NOT EXISTS auth.audit_sinks (
    tenant_id     TEXT PRIMARY KEY,
    url           TEXT NOT NULL,
    secret_enc    TEXT NOT NULL,
    cursor_seq    BIGINT NOT NULL,
    created_at    DOUBLE PRECISION NOT NULL,
    updated_at    DOUBLE PRECISION NOT NULL,
    last_ok_at    DOUBLE PRECISION,
    last_error_at DOUBLE PRECISION,
    last_error    TEXT,
    last_test_at  DOUBLE PRECISION
);
ALTER TABLE auth.tenant_audit
    ADD COLUMN IF NOT EXISTS seq BIGINT,
    ADD COLUMN IF NOT EXISTS prev_hash TEXT,
    ADD COLUMN IF NOT EXISTS hash TEXT,
    ADD COLUMN IF NOT EXISTS delegation TEXT,
    ADD COLUMN IF NOT EXISTS sealed_count BIGINT;
CREATE UNIQUE INDEX IF NOT EXISTS idx_auth_tenant_audit_seq ON auth.tenant_audit (tenant_id, seq);
CREATE TABLE IF NOT EXISTS auth.grant_request_blocks (
    tenant_id      TEXT NOT NULL,
    blocked_tenant TEXT NOT NULL,
    created_at     DOUBLE PRECISION NOT NULL,
    PRIMARY KEY (tenant_id, blocked_tenant)
);
CREATE TABLE IF NOT EXISTS auth.session_meta (
    session_id TEXT PRIMARY KEY,
    user_id    TEXT NOT NULL,
    method     TEXT NOT NULL,
    device     TEXT,
    browser    TEXT,
    created_at DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_auth_session_meta_user ON auth.session_meta (user_id, created_at);
ALTER TABLE auth.tenant_audit
    ADD COLUMN IF NOT EXISTS actor_salt TEXT,
    ADD COLUMN IF NOT EXISTS actor_digest TEXT,
    ADD COLUMN IF NOT EXISTS subject_salt TEXT,
    ADD COLUMN IF NOT EXISTS subject_digest TEXT,
    ADD COLUMN IF NOT EXISTS delegation_salt TEXT,
    ADD COLUMN IF NOT EXISTS delegation_digest TEXT,
    ADD COLUMN IF NOT EXISTS redacted BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE auth.agent_instances ADD COLUMN IF NOT EXISTS removed_at DOUBLE PRECISION;
CREATE TABLE IF NOT EXISTS auth.account_state (
    user_id      TEXT PRIMARY KEY,
    status       TEXT NOT NULL,
    delete_after DOUBLE PRECISION,
    erase        BOOLEAN NOT NULL DEFAULT FALSE,
    requested_at DOUBLE PRECISION NOT NULL,
    updated_at   DOUBLE PRECISION NOT NULL
);
CREATE TABLE IF NOT EXISTS auth.erasure_holds (
    tenant_id  TEXT NOT NULL,
    user_id    TEXT NOT NULL,
    placed_by  TEXT NOT NULL,
    created_at DOUBLE PRECISION NOT NULL,
    PRIMARY KEY (tenant_id, user_id)
);
CREATE TABLE IF NOT EXISTS auth.account_exports (
    user_id TEXT PRIMARY KEY,
    last_at DOUBLE PRECISION NOT NULL
);
CREATE TABLE IF NOT EXISTS auth.user_photos (
    user_id      TEXT PRIMARY KEY,
    content_type TEXT NOT NULL,
    bytes        BYTEA NOT NULL,
    updated_at   DOUBLE PRECISION NOT NULL
);
"#;

/// ALTERs; the runner tolerates "duplicate column name" on re-run.
#[cfg(feature = "backend-sqlite")]
pub(crate) const SQLITE_DDL_V22_COLUMNS: &[(&str, &str)] = &[
    (
        "agent_profiles_persona_public",
        "ALTER TABLE auth.agent_profiles ADD COLUMN persona_public TEXT NOT NULL DEFAULT '{}'",
    ),
    (
        "agent_profiles_persona_private",
        "ALTER TABLE auth.agent_profiles ADD COLUMN persona_private TEXT NOT NULL DEFAULT '{}'",
    ),
    (
        "agent_profiles_icon",
        "ALTER TABLE auth.agent_profiles ADD COLUMN icon BLOB",
    ),
    (
        "agent_profiles_icon_type",
        "ALTER TABLE auth.agent_profiles ADD COLUMN icon_type TEXT",
    ),
    (
        "tenant_audit_source",
        "ALTER TABLE auth.tenant_audit ADD COLUMN source TEXT",
    ),
    (
        "tenant_invites_email",
        "ALTER TABLE auth.tenant_invites ADD COLUMN email TEXT",
    ),
    (
        "passkeys_last_used_at",
        "ALTER TABLE auth.passkeys ADD COLUMN last_used_at REAL",
    ),
    (
        "zanzibar_tuples_expires_at",
        "ALTER TABLE auth.zanzibar_tuples ADD COLUMN expires_at REAL",
    ),
    (
        "tenant_audit_seq",
        "ALTER TABLE auth.tenant_audit ADD COLUMN seq INTEGER",
    ),
    (
        "tenant_audit_prev_hash",
        "ALTER TABLE auth.tenant_audit ADD COLUMN prev_hash TEXT",
    ),
    (
        "tenant_audit_hash",
        "ALTER TABLE auth.tenant_audit ADD COLUMN hash TEXT",
    ),
    (
        "tenant_audit_delegation",
        "ALTER TABLE auth.tenant_audit ADD COLUMN delegation TEXT",
    ),
    (
        "tenant_audit_sealed_count",
        "ALTER TABLE auth.tenant_audit ADD COLUMN sealed_count INTEGER",
    ),
    (
        "tenant_audit_actor_salt",
        "ALTER TABLE auth.tenant_audit ADD COLUMN actor_salt TEXT",
    ),
    (
        "tenant_audit_actor_digest",
        "ALTER TABLE auth.tenant_audit ADD COLUMN actor_digest TEXT",
    ),
    (
        "tenant_audit_subject_salt",
        "ALTER TABLE auth.tenant_audit ADD COLUMN subject_salt TEXT",
    ),
    (
        "tenant_audit_subject_digest",
        "ALTER TABLE auth.tenant_audit ADD COLUMN subject_digest TEXT",
    ),
    (
        "tenant_audit_delegation_salt",
        "ALTER TABLE auth.tenant_audit ADD COLUMN delegation_salt TEXT",
    ),
    (
        "tenant_audit_delegation_digest",
        "ALTER TABLE auth.tenant_audit ADD COLUMN delegation_digest TEXT",
    ),
    (
        "tenant_audit_redacted",
        "ALTER TABLE auth.tenant_audit ADD COLUMN redacted INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "agent_instances_removed_at",
        "ALTER TABLE auth.agent_instances ADD COLUMN removed_at REAL",
    ),
    (
        "idx_tenant_audit_seq",
        "CREATE UNIQUE INDEX IF NOT EXISTS auth.idx_auth_tenant_audit_seq ON tenant_audit (tenant_id, seq)",
    ),
    (
        "idx_zanzibar_tuples_expiry",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_zanzibar_tuples_expiry \
         ON zanzibar_tuples (expires_at) WHERE expires_at IS NOT NULL",
    ),
];

/// New tables, run after the column changes.
#[cfg(feature = "backend-sqlite")]
pub(crate) const SQLITE_DDL_V22: &[(&str, &str)] = &[
    (
        "tenant_audit_head",
        "CREATE TABLE IF NOT EXISTS auth.tenant_audit_head (
            tenant_id TEXT PRIMARY KEY, seq INTEGER NOT NULL, hash TEXT NOT NULL,
            chain_start REAL NOT NULL, anchor_seq INTEGER NOT NULL, anchor_hash TEXT NOT NULL,
            dropped INTEGER NOT NULL, updated_at REAL NOT NULL
        )",
    ),
    (
        "audit_settings",
        "CREATE TABLE IF NOT EXISTS auth.audit_settings (
            tenant_id TEXT PRIMARY KEY, retention_days INTEGER NOT NULL,
            pending_days INTEGER, pending_at REAL, updated_at REAL NOT NULL
        )",
    ),
    (
        "audit_sinks",
        "CREATE TABLE IF NOT EXISTS auth.audit_sinks (
            tenant_id TEXT PRIMARY KEY, url TEXT NOT NULL, secret_enc TEXT NOT NULL,
            cursor_seq INTEGER NOT NULL, created_at REAL NOT NULL, updated_at REAL NOT NULL,
            last_ok_at REAL, last_error_at REAL, last_error TEXT, last_test_at REAL
        )",
    ),
    (
        "grant_request_blocks",
        "CREATE TABLE IF NOT EXISTS auth.grant_request_blocks (
            tenant_id      TEXT NOT NULL,
            blocked_tenant TEXT NOT NULL,
            created_at     REAL NOT NULL,
            PRIMARY KEY (tenant_id, blocked_tenant)
        )",
    ),
    (
        "session_meta",
        "CREATE TABLE IF NOT EXISTS auth.session_meta (
            session_id TEXT PRIMARY KEY,
            user_id    TEXT NOT NULL,
            method     TEXT NOT NULL,
            device     TEXT,
            browser    TEXT,
            created_at REAL NOT NULL
        )",
    ),
    (
        "idx_session_meta_user",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_session_meta_user ON session_meta (user_id, created_at)",
    ),
    (
        "account_state",
        "CREATE TABLE IF NOT EXISTS auth.account_state (
            user_id TEXT PRIMARY KEY, status TEXT NOT NULL, delete_after REAL,
            erase INTEGER NOT NULL DEFAULT 0, requested_at REAL NOT NULL, updated_at REAL NOT NULL
        )",
    ),
    (
        "erasure_holds",
        "CREATE TABLE IF NOT EXISTS auth.erasure_holds (
            tenant_id TEXT NOT NULL, user_id TEXT NOT NULL, placed_by TEXT NOT NULL,
            created_at REAL NOT NULL, PRIMARY KEY (tenant_id, user_id)
        )",
    ),
    (
        "account_exports",
        "CREATE TABLE IF NOT EXISTS auth.account_exports (user_id TEXT PRIMARY KEY, last_at REAL NOT NULL)",
    ),
    (
        "user_photos",
        "CREATE TABLE IF NOT EXISTS auth.user_photos (
            user_id TEXT PRIMARY KEY, content_type TEXT NOT NULL, bytes BLOB NOT NULL, updated_at REAL NOT NULL
        )",
    ),
];

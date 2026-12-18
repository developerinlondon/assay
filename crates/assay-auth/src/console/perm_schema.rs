//! Permissions console tables: per-action grants, console-side agent
//! details, and staged grant changes awaiting review.

pub const PG_DDL_PERM: &str = r#"
CREATE TABLE IF NOT EXISTS auth.perm_action_grants (
    tenant_id  TEXT NOT NULL,
    subject    TEXT NOT NULL,
    service    TEXT NOT NULL,
    action     TEXT NOT NULL,
    scope      TEXT,
    expires_at DOUBLE PRECISION,
    granted_by TEXT NOT NULL,
    granted_at DOUBLE PRECISION NOT NULL,
    PRIMARY KEY (tenant_id, subject, service, action)
);
CREATE TABLE IF NOT EXISTS auth.perm_agent_details (
    instance_id   TEXT PRIMARY KEY REFERENCES auth.agent_instances(id) ON DELETE CASCADE,
    tenant_id     TEXT NOT NULL,
    display_name  TEXT,
    role          TEXT,
    catalog_id    TEXT,
    tags          TEXT NOT NULL DEFAULT '[]',
    runs_on       TEXT,
    avatar        TEXT,
    updated_at    DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_auth_perm_agent_details_tenant
    ON auth.perm_agent_details (tenant_id);
CREATE TABLE IF NOT EXISTS auth.perm_reports_to (
    tenant_id  TEXT NOT NULL,
    subject    TEXT NOT NULL,
    reports_to TEXT NOT NULL,
    PRIMARY KEY (tenant_id, subject)
);
CREATE TABLE IF NOT EXISTS auth.perm_staged_changes (
    id         TEXT PRIMARY KEY,
    tenant_id  TEXT NOT NULL,
    key        TEXT NOT NULL,
    created_by TEXT NOT NULL,
    created_at DOUBLE PRECISION NOT NULL,
    change     TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_auth_perm_staged_key
    ON auth.perm_staged_changes (tenant_id, key);
"#;

pub const SQLITE_DDL_PERM: &[(&str, &str)] = &[
    (
        "perm_action_grants",
        "CREATE TABLE IF NOT EXISTS auth.perm_action_grants (
        tenant_id  TEXT NOT NULL,
        subject    TEXT NOT NULL,
        service    TEXT NOT NULL,
        action     TEXT NOT NULL,
        scope      TEXT,
        expires_at REAL,
        granted_by TEXT NOT NULL,
        granted_at REAL NOT NULL,
        PRIMARY KEY (tenant_id, subject, service, action)
    )",
    ),
    (
        "perm_agent_details",
        "CREATE TABLE IF NOT EXISTS auth.perm_agent_details (
        instance_id   TEXT PRIMARY KEY REFERENCES agent_instances(id) ON DELETE CASCADE,
        tenant_id     TEXT NOT NULL,
        display_name  TEXT,
        role          TEXT,
        catalog_id    TEXT,
        tags          TEXT NOT NULL DEFAULT '[]',
        runs_on       TEXT,
        avatar        TEXT,
        updated_at    REAL NOT NULL
    )",
    ),
    (
        "idx_perm_agent_details_tenant",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_perm_agent_details_tenant \
         ON perm_agent_details (tenant_id)",
    ),
    (
        "perm_reports_to",
        "CREATE TABLE IF NOT EXISTS auth.perm_reports_to (
        tenant_id  TEXT NOT NULL,
        subject    TEXT NOT NULL,
        reports_to TEXT NOT NULL,
        PRIMARY KEY (tenant_id, subject)
    )",
    ),
    (
        "perm_staged_changes",
        "CREATE TABLE IF NOT EXISTS auth.perm_staged_changes (
        id         TEXT PRIMARY KEY,
        tenant_id  TEXT NOT NULL,
        key        TEXT NOT NULL,
        created_by TEXT NOT NULL,
        created_at REAL NOT NULL,
        change     TEXT NOT NULL
    )",
    ),
    (
        "idx_perm_staged_key",
        "CREATE UNIQUE INDEX IF NOT EXISTS auth.idx_auth_perm_staged_key \
         ON perm_staged_changes (tenant_id, key)",
    ),
];

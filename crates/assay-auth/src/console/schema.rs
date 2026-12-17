//! V19: tenant console tables — groups, pending grant requests, personal
//! access tokens, the tenant audit feed, agent last-seen, MCP client
//! connections, passkey names, tenant members and invites, danger-zone
//! confirmations and tenant state, and notification preferences.

pub const PG_DDL_V19: &str = r#"
CREATE TABLE IF NOT EXISTS auth.agentid_groups (
    id          TEXT PRIMARY KEY,
    tenant_id   TEXT NOT NULL,
    slug        TEXT NOT NULL,
    name        TEXT NOT NULL,
    created_at  DOUBLE PRECISION NOT NULL,
    updated_at  DOUBLE PRECISION NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_auth_agentid_groups_slug
    ON auth.agentid_groups (tenant_id, slug);
CREATE TABLE IF NOT EXISTS auth.grant_requests (
    id           TEXT PRIMARY KEY,
    tenant_id    TEXT NOT NULL,
    object       TEXT NOT NULL,
    relation     TEXT NOT NULL,
    subject      TEXT NOT NULL,
    status       TEXT NOT NULL,
    requested_by TEXT NOT NULL,
    reason       TEXT,
    created_at   DOUBLE PRECISION NOT NULL,
    decided_at   DOUBLE PRECISION,
    decided_by   TEXT
);
CREATE INDEX IF NOT EXISTS idx_auth_grant_requests_tenant
    ON auth.grant_requests (tenant_id, status, created_at);
CREATE TABLE IF NOT EXISTS auth.personal_tokens (
    id           TEXT PRIMARY KEY,
    user_id      TEXT NOT NULL,
    tenant_id    TEXT NOT NULL,
    name         TEXT NOT NULL,
    token_hash   TEXT NOT NULL UNIQUE,
    prefix       TEXT NOT NULL,
    scopes       TEXT NOT NULL,
    created_at   DOUBLE PRECISION NOT NULL,
    expires_at   DOUBLE PRECISION NOT NULL,
    last_used_at DOUBLE PRECISION,
    revoked_at   DOUBLE PRECISION
);
CREATE INDEX IF NOT EXISTS idx_auth_personal_tokens_user
    ON auth.personal_tokens (user_id);
CREATE TABLE IF NOT EXISTS auth.tenant_audit (
    id          TEXT PRIMARY KEY,
    tenant_id   TEXT NOT NULL,
    created_at  DOUBLE PRECISION NOT NULL,
    last_at     DOUBLE PRECISION NOT NULL,
    kind        TEXT NOT NULL,
    action      TEXT NOT NULL,
    outcome     TEXT NOT NULL,
    actor       TEXT NOT NULL,
    agent_did   TEXT,
    key_id      TEXT,
    subject     TEXT,
    detail      TEXT NOT NULL DEFAULT '{}',
    count       BIGINT NOT NULL DEFAULT 1,
    dedupe_key  TEXT
);
CREATE INDEX IF NOT EXISTS idx_auth_tenant_audit_page
    ON auth.tenant_audit (tenant_id, created_at, id);
CREATE INDEX IF NOT EXISTS idx_auth_tenant_audit_dedupe
    ON auth.tenant_audit (tenant_id, dedupe_key, last_at);
CREATE TABLE IF NOT EXISTS auth.agent_last_seen (
    instance_id  TEXT PRIMARY KEY REFERENCES auth.agent_instances(id) ON DELETE CASCADE,
    tenant_id    TEXT NOT NULL,
    last_seen_at DOUBLE PRECISION NOT NULL,
    key_id       TEXT
);
CREATE INDEX IF NOT EXISTS idx_auth_agent_last_seen_tenant
    ON auth.agent_last_seen (tenant_id);
CREATE TABLE IF NOT EXISTS auth.mcp_connections (
    tenant_id   TEXT NOT NULL,
    client_id   TEXT NOT NULL,
    kind        TEXT NOT NULL,
    instance_id TEXT,
    reserved_at DOUBLE PRECISION,
    created_at  DOUBLE PRECISION NOT NULL,
    updated_at  DOUBLE PRECISION NOT NULL,
    PRIMARY KEY (tenant_id, client_id)
);
CREATE TABLE IF NOT EXISTS auth.tenant_members (
    tenant_id   TEXT NOT NULL,
    user_id     TEXT NOT NULL,
    role        TEXT NOT NULL,
    created_at  DOUBLE PRECISION NOT NULL,
    updated_at  DOUBLE PRECISION NOT NULL,
    PRIMARY KEY (tenant_id, user_id)
);
CREATE INDEX IF NOT EXISTS idx_auth_tenant_members_user
    ON auth.tenant_members (user_id);
CREATE TABLE IF NOT EXISTS auth.tenant_invites (
    id          TEXT PRIMARY KEY,
    tenant_id   TEXT NOT NULL,
    code_hash   TEXT NOT NULL UNIQUE,
    role        TEXT NOT NULL,
    created_by  TEXT NOT NULL,
    created_at  DOUBLE PRECISION NOT NULL,
    expires_at  DOUBLE PRECISION NOT NULL,
    used_by     TEXT,
    used_at     DOUBLE PRECISION,
    revoked_at  DOUBLE PRECISION
);
CREATE INDEX IF NOT EXISTS idx_auth_tenant_invites_tenant
    ON auth.tenant_invites (tenant_id);
CREATE TABLE IF NOT EXISTS auth.danger_confirmations (
    token_hash  TEXT PRIMARY KEY,
    tenant_id   TEXT NOT NULL,
    user_id     TEXT NOT NULL,
    action      TEXT NOT NULL,
    params      TEXT NOT NULL DEFAULT '{}',
    created_at  DOUBLE PRECISION NOT NULL,
    expires_at  DOUBLE PRECISION NOT NULL,
    used_at     DOUBLE PRECISION
);
CREATE TABLE IF NOT EXISTS auth.tenant_state (
    tenant_id    TEXT PRIMARY KEY,
    status       TEXT NOT NULL,
    delete_after DOUBLE PRECISION,
    requested_by TEXT NOT NULL,
    updated_at   DOUBLE PRECISION NOT NULL
);
CREATE TABLE IF NOT EXISTS auth.notification_prefs (
    user_id     TEXT PRIMARY KEY,
    prefs       TEXT NOT NULL,
    updated_at  DOUBLE PRECISION NOT NULL
);
ALTER TABLE auth.passkeys ADD COLUMN IF NOT EXISTS name TEXT;
INSERT INTO auth.mcp_connections (tenant_id, client_id, kind, instance_id, created_at, updated_at)
SELECT i.tenant_id, r.client_id,
       CASE WHEN r.client_id LIKE 'https://%' THEN 'cimd'
            WHEN r.client_id LIKE 'dcr\_%' THEN 'dcr' ELSE 'static' END,
       MAX(i.id), MIN(r.issued_at), MAX(r.issued_at)
FROM auth.oidc_refresh_tokens r
JOIN auth.agent_instances i ON i.did = r.user_id
WHERE i.custody = 'engine' AND NOT r.revoked
GROUP BY i.tenant_id, r.client_id
ON CONFLICT DO NOTHING;
"#;

pub const SQLITE_DDL_V19: &[(&str, &str)] = &[
    (
        "agentid_groups",
        "CREATE TABLE IF NOT EXISTS auth.agentid_groups (
        id          TEXT PRIMARY KEY,
        tenant_id   TEXT NOT NULL,
        slug        TEXT NOT NULL,
        name        TEXT NOT NULL,
        created_at  REAL NOT NULL,
        updated_at  REAL NOT NULL
    )",
    ),
    (
        "idx_agentid_groups_slug",
        "CREATE UNIQUE INDEX IF NOT EXISTS auth.idx_auth_agentid_groups_slug \
         ON agentid_groups (tenant_id, slug)",
    ),
    (
        "grant_requests",
        "CREATE TABLE IF NOT EXISTS auth.grant_requests (
        id           TEXT PRIMARY KEY,
        tenant_id    TEXT NOT NULL,
        object       TEXT NOT NULL,
        relation     TEXT NOT NULL,
        subject      TEXT NOT NULL,
        status       TEXT NOT NULL,
        requested_by TEXT NOT NULL,
        reason       TEXT,
        created_at   REAL NOT NULL,
        decided_at   REAL,
        decided_by   TEXT
    )",
    ),
    (
        "idx_grant_requests_tenant",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_grant_requests_tenant \
         ON grant_requests (tenant_id, status, created_at)",
    ),
    (
        "personal_tokens",
        "CREATE TABLE IF NOT EXISTS auth.personal_tokens (
        id           TEXT PRIMARY KEY,
        user_id      TEXT NOT NULL,
        tenant_id    TEXT NOT NULL,
        name         TEXT NOT NULL,
        token_hash   TEXT NOT NULL UNIQUE,
        prefix       TEXT NOT NULL,
        scopes       TEXT NOT NULL,
        created_at   REAL NOT NULL,
        expires_at   REAL NOT NULL,
        last_used_at REAL,
        revoked_at   REAL
    )",
    ),
    (
        "idx_personal_tokens_user",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_personal_tokens_user \
         ON personal_tokens (user_id)",
    ),
    (
        "tenant_audit",
        "CREATE TABLE IF NOT EXISTS auth.tenant_audit (
        id          TEXT PRIMARY KEY,
        tenant_id   TEXT NOT NULL,
        created_at  REAL NOT NULL,
        last_at     REAL NOT NULL,
        kind        TEXT NOT NULL,
        action      TEXT NOT NULL,
        outcome     TEXT NOT NULL,
        actor       TEXT NOT NULL,
        agent_did   TEXT,
        key_id      TEXT,
        subject     TEXT,
        detail      TEXT NOT NULL DEFAULT '{}',
        count       INTEGER NOT NULL DEFAULT 1,
        dedupe_key  TEXT
    )",
    ),
    (
        "idx_tenant_audit_page",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_tenant_audit_page \
         ON tenant_audit (tenant_id, created_at, id)",
    ),
    (
        "idx_tenant_audit_dedupe",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_tenant_audit_dedupe \
         ON tenant_audit (tenant_id, dedupe_key, last_at)",
    ),
    (
        "agent_last_seen",
        "CREATE TABLE IF NOT EXISTS auth.agent_last_seen (
        instance_id  TEXT PRIMARY KEY REFERENCES agent_instances(id) ON DELETE CASCADE,
        tenant_id    TEXT NOT NULL,
        last_seen_at REAL NOT NULL,
        key_id       TEXT
    )",
    ),
    (
        "idx_agent_last_seen_tenant",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_agent_last_seen_tenant \
         ON agent_last_seen (tenant_id)",
    ),
    (
        "mcp_connections",
        "CREATE TABLE IF NOT EXISTS auth.mcp_connections (
        tenant_id   TEXT NOT NULL,
        client_id   TEXT NOT NULL,
        kind        TEXT NOT NULL,
        instance_id TEXT,
        reserved_at REAL,
        created_at  REAL NOT NULL,
        updated_at  REAL NOT NULL,
        PRIMARY KEY (tenant_id, client_id)
    )",
    ),
    (
        "tenant_members",
        "CREATE TABLE IF NOT EXISTS auth.tenant_members (
        tenant_id   TEXT NOT NULL,
        user_id     TEXT NOT NULL,
        role        TEXT NOT NULL,
        created_at  REAL NOT NULL,
        updated_at  REAL NOT NULL,
        PRIMARY KEY (tenant_id, user_id)
    )",
    ),
    (
        "idx_tenant_members_user",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_tenant_members_user \
         ON tenant_members (user_id)",
    ),
    (
        "tenant_invites",
        "CREATE TABLE IF NOT EXISTS auth.tenant_invites (
        id          TEXT PRIMARY KEY,
        tenant_id   TEXT NOT NULL,
        code_hash   TEXT NOT NULL UNIQUE,
        role        TEXT NOT NULL,
        created_by  TEXT NOT NULL,
        created_at  REAL NOT NULL,
        expires_at  REAL NOT NULL,
        used_by     TEXT,
        used_at     REAL,
        revoked_at  REAL
    )",
    ),
    (
        "idx_tenant_invites_tenant",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_tenant_invites_tenant \
         ON tenant_invites (tenant_id)",
    ),
    (
        "danger_confirmations",
        "CREATE TABLE IF NOT EXISTS auth.danger_confirmations (
        token_hash  TEXT PRIMARY KEY,
        tenant_id   TEXT NOT NULL,
        user_id     TEXT NOT NULL,
        action      TEXT NOT NULL,
        params      TEXT NOT NULL DEFAULT '{}',
        created_at  REAL NOT NULL,
        expires_at  REAL NOT NULL,
        used_at     REAL
    )",
    ),
    (
        "tenant_state",
        "CREATE TABLE IF NOT EXISTS auth.tenant_state (
        tenant_id    TEXT PRIMARY KEY,
        status       TEXT NOT NULL,
        delete_after REAL,
        requested_by TEXT NOT NULL,
        updated_at   REAL NOT NULL
    )",
    ),
    (
        "notification_prefs",
        "CREATE TABLE IF NOT EXISTS auth.notification_prefs (
        user_id     TEXT PRIMARY KEY,
        prefs       TEXT NOT NULL,
        updated_at  REAL NOT NULL
    )",
    ),
    (
        "mcp_connections_backfill",
        "INSERT OR IGNORE INTO auth.mcp_connections
            (tenant_id, client_id, kind, instance_id, created_at, updated_at)
         SELECT i.tenant_id, r.client_id,
                CASE WHEN r.client_id LIKE 'https://%' THEN 'cimd'
                     WHEN substr(r.client_id, 1, 4) = 'dcr_' THEN 'dcr' ELSE 'static' END,
                MAX(i.id), MIN(r.issued_at), MAX(r.issued_at)
         FROM auth.oidc_refresh_tokens r
         JOIN auth.agent_instances i ON i.did = r.user_id
         WHERE i.custody = 'engine' AND NOT r.revoked
         GROUP BY i.tenant_id, r.client_id",
    ),
];

pub const SQLITE_DDL_V19_COLUMNS: &[(&str, &str)] = &[(
    "passkeys_name",
    "ALTER TABLE auth.passkeys ADD COLUMN name TEXT",
)];

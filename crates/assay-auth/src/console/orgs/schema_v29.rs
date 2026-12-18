//! Auth V29: the Org screens. Links between Orgs (one row per side, each
//! holding that side's terms) and each Org's inbound policy, agent join
//! codes and the joins they produce, and the human DID `memberOf` opt-in.

pub(crate) const SCREENS_VERSION: i32 = 29;

#[cfg(any(feature = "backend-postgres", test))]
pub(crate) const PG_DDL_SCREENS: &str = r#"
ALTER TABLE auth.tenants ADD COLUMN IF NOT EXISTS inbound_policy TEXT;
CREATE TABLE IF NOT EXISTS auth.org_links (
    tenant_id  TEXT NOT NULL,
    peer_id    TEXT NOT NULL,
    who        TEXT NOT NULL,
    reachable  TEXT NOT NULL,
    ask        TEXT NOT NULL,
    created_by TEXT NOT NULL,
    created_at DOUBLE PRECISION NOT NULL,
    updated_at DOUBLE PRECISION NOT NULL,
    PRIMARY KEY (tenant_id, peer_id)
);
CREATE INDEX IF NOT EXISTS idx_auth_org_links_peer ON auth.org_links (peer_id);
CREATE TABLE IF NOT EXISTS auth.agent_join_codes (
    id         TEXT PRIMARY KEY,
    tenant_id  TEXT NOT NULL,
    code_hash  TEXT NOT NULL UNIQUE,
    created_by TEXT NOT NULL,
    created_at DOUBLE PRECISION NOT NULL,
    expires_at DOUBLE PRECISION NOT NULL,
    max_uses   BIGINT NOT NULL,
    uses       BIGINT NOT NULL DEFAULT 0,
    revoked_at DOUBLE PRECISION
);
CREATE INDEX IF NOT EXISTS idx_auth_agent_join_codes_tenant ON auth.agent_join_codes (tenant_id);
CREATE TABLE IF NOT EXISTS auth.agent_joins (
    id           TEXT PRIMARY KEY,
    tenant_id    TEXT NOT NULL,
    code_id      TEXT NOT NULL,
    display_name TEXT NOT NULL,
    public_key   TEXT NOT NULL,
    runtime      TEXT,
    asked_from   TEXT,
    status       TEXT NOT NULL,
    instance_id  TEXT,
    did          TEXT,
    decided_by   TEXT,
    decided_at   DOUBLE PRECISION,
    created_at   DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_auth_agent_joins_tenant ON auth.agent_joins (tenant_id, status);
CREATE TABLE IF NOT EXISTS auth.member_of_published (
    user_id    TEXT PRIMARY KEY,
    created_at DOUBLE PRECISION NOT NULL
);
"#;

#[cfg(feature = "backend-sqlite")]
pub(crate) const SQLITE_DDL_SCREENS: &[(&str, &str)] = &[
    (
        "org_links",
        "CREATE TABLE IF NOT EXISTS auth.org_links (
            tenant_id TEXT NOT NULL, peer_id TEXT NOT NULL, who TEXT NOT NULL,
            reachable TEXT NOT NULL, ask TEXT NOT NULL, created_by TEXT NOT NULL,
            created_at REAL NOT NULL, updated_at REAL NOT NULL,
            PRIMARY KEY (tenant_id, peer_id)
        )",
    ),
    (
        "org_links_peer",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_org_links_peer ON org_links (peer_id)",
    ),
    (
        "agent_join_codes",
        "CREATE TABLE IF NOT EXISTS auth.agent_join_codes (
            id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, code_hash TEXT NOT NULL UNIQUE,
            created_by TEXT NOT NULL, created_at REAL NOT NULL, expires_at REAL NOT NULL,
            max_uses INTEGER NOT NULL, uses INTEGER NOT NULL DEFAULT 0, revoked_at REAL
        )",
    ),
    (
        "agent_join_codes_tenant",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_agent_join_codes_tenant ON agent_join_codes (tenant_id)",
    ),
    (
        "agent_joins",
        "CREATE TABLE IF NOT EXISTS auth.agent_joins (
            id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, code_id TEXT NOT NULL,
            display_name TEXT NOT NULL, public_key TEXT NOT NULL, runtime TEXT,
            asked_from TEXT, status TEXT NOT NULL, instance_id TEXT, did TEXT,
            decided_by TEXT, decided_at REAL, created_at REAL NOT NULL
        )",
    ),
    (
        "agent_joins_tenant",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_agent_joins_tenant ON agent_joins (tenant_id, status)",
    ),
    (
        "member_of_published",
        "CREATE TABLE IF NOT EXISTS auth.member_of_published (
            user_id TEXT PRIMARY KEY, created_at REAL NOT NULL
        )",
    ),
];

#[cfg(feature = "backend-sqlite")]
pub(crate) const SQLITE_DDL_SCREENS_COLUMNS: &[(&str, &str)] = &[(
    "tenants_inbound_policy",
    "ALTER TABLE auth.tenants ADD COLUMN inbound_policy TEXT",
)];

//! Auth V35: the engine contract for services —
//! `auth.org_service_bindings`, one external reference per (Org,
//! service DID) pair. (The per-Org revision fingerprint EC1 returns is
//! derived from `auth.authz_grants`, so no counter column is needed.)

pub(crate) const PEG_CONTRACT_VERSION: i32 =
    crate::oidc_provider::org_consent::services::CLIENT_SERVICES_VERSION + 1;

#[cfg(any(feature = "backend-postgres", test))]
pub(crate) const PG_DDL_PEG_CONTRACT: &str = r#"
CREATE TABLE IF NOT EXISTS auth.org_service_bindings (
    id           TEXT PRIMARY KEY,
    tenant_id    TEXT NOT NULL,
    service_did  TEXT NOT NULL,
    external_ref TEXT NOT NULL,
    created_at   DOUBLE PRECISION NOT NULL,
    UNIQUE (tenant_id, service_did)
);
CREATE INDEX IF NOT EXISTS idx_auth_org_service_bindings_service
    ON auth.org_service_bindings (service_did);
"#;

#[cfg(feature = "backend-sqlite")]
pub(crate) const SQLITE_DDL_PEG_CONTRACT: &[(&str, &str)] = &[
    (
        "org_service_bindings",
        "CREATE TABLE IF NOT EXISTS auth.org_service_bindings (
            id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, service_did TEXT NOT NULL,
            external_ref TEXT NOT NULL, created_at REAL NOT NULL,
            UNIQUE (tenant_id, service_did)
        )",
    ),
    (
        "org_service_bindings_service_idx",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_org_service_bindings_service \
         ON org_service_bindings (service_did)",
    ),
];


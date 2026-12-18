//! Auth V30: an authorization bound to one Org. Codes and refresh tokens
//! carry the Org the user picked at consent, and remembered consent is
//! kept per (user, client, Org).

pub(crate) const ORG_CONSENT_VERSION: i32 = crate::console::orgs::schema_v29::SCREENS_VERSION + 1;

#[cfg(any(feature = "backend-postgres", test))]
pub(crate) const PG_DDL_ORG_CONSENT: &str = r#"
ALTER TABLE auth.oidc_authorization_codes ADD COLUMN IF NOT EXISTS org_id TEXT;
ALTER TABLE auth.oidc_refresh_tokens ADD COLUMN IF NOT EXISTS org_id TEXT;
CREATE TABLE IF NOT EXISTS auth.oidc_org_consents (
    user_id    TEXT NOT NULL,
    client_id  TEXT NOT NULL,
    org_id     TEXT NOT NULL,
    scopes     TEXT NOT NULL,
    granted_at DOUBLE PRECISION NOT NULL,
    PRIMARY KEY (user_id, client_id, org_id)
);
"#;

#[cfg(feature = "backend-sqlite")]
pub(crate) const SQLITE_DDL_ORG_CONSENT: &[(&str, &str)] = &[(
    "oidc_org_consents",
    "CREATE TABLE IF NOT EXISTS auth.oidc_org_consents (
        user_id TEXT NOT NULL, client_id TEXT NOT NULL, org_id TEXT NOT NULL,
        scopes TEXT NOT NULL, granted_at REAL NOT NULL,
        PRIMARY KEY (user_id, client_id, org_id)
    )",
)];

#[cfg(feature = "backend-sqlite")]
pub(crate) const SQLITE_DDL_ORG_CONSENT_COLUMNS: &[(&str, &str)] = &[
    (
        "oidc_codes_org_id",
        "ALTER TABLE auth.oidc_authorization_codes ADD COLUMN org_id TEXT",
    ),
    (
        "oidc_refresh_org_id",
        "ALTER TABLE auth.oidc_refresh_tokens ADD COLUMN org_id TEXT",
    ),
];

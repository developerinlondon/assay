//! Auth V31: when an upstream identity was linked and the email it last
//! reported, shown on the account's sign-in methods.

pub(crate) const SIGN_IN_METHODS_VERSION: i32 =
    crate::oidc_provider::schema_v30::ORG_CONSENT_VERSION + 1;

#[cfg(any(feature = "backend-postgres", test))]
pub(crate) const PG_DDL_SIGN_IN_METHODS: &str = r#"
ALTER TABLE auth.user_upstream ADD COLUMN IF NOT EXISTS email TEXT;
ALTER TABLE auth.user_upstream ADD COLUMN IF NOT EXISTS linked_at DOUBLE PRECISION;
"#;

#[cfg(feature = "backend-sqlite")]
pub(crate) const SQLITE_DDL_SIGN_IN_METHODS_COLUMNS: &[(&str, &str)] = &[
    (
        "user_upstream_email",
        "ALTER TABLE auth.user_upstream ADD COLUMN email TEXT",
    ),
    (
        "user_upstream_linked_at",
        "ALTER TABLE auth.user_upstream ADD COLUMN linked_at REAL",
    ),
];

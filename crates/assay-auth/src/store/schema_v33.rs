//! Auth V33: stored DIDs move from [`LEGACY_DID_PREFIX`] to
//! [`AGENT_DID_DOMAIN`], bare or inside a principal reference such as
//! `agentid_agent:<did>`. `auth.tenant_audit` keeps what it recorded: its
//! hash chain covers `agent_did` and commits to `actor` and `subject`.

use crate::store::types::{AGENT_DID_DOMAIN, LEGACY_DID_PREFIX};

pub(crate) const DID_DOMAIN_VERSION: i32 = crate::authz::schema::AUTHZ_GRANTS_VERSION + 1;

pub const DID_COLUMNS: &[(&str, &str)] = &[
    ("auth.agent_instances", "did"),
    ("auth.agent_instances", "enrolled_by"),
    ("auth.agent_identity_events", "did"),
    ("auth.agent_identity_events", "actor"),
    ("auth.agent_keys", "added_by"),
    ("auth.agent_reenrol_codes", "issued_by"),
    ("auth.agent_joins", "did"),
    ("auth.agent_joins", "decided_by"),
    ("auth.agent_join_codes", "created_by"),
    ("auth.subscriptions", "service_did"),
    ("auth.tenants", "did"),
    ("auth.authz_grants", "principal"),
    ("auth.authz_grants", "granted_by"),
    ("auth.authz_grants", "scope"),
    ("auth.zanzibar_tuples", "object_id"),
    ("auth.zanzibar_tuples", "subject_id"),
    ("auth.grant_requests", "requested_by"),
    ("auth.grant_requests", "object"),
    ("auth.grant_requests", "subject"),
    ("auth.grant_requests", "decided_by"),
    ("auth.perm_action_grants", "subject"),
    ("auth.perm_action_grants", "granted_by"),
    ("auth.perm_reports_to", "subject"),
    ("auth.perm_reports_to", "reports_to"),
    ("auth.perm_staged_changes", "key"),
    ("auth.perm_staged_changes", "created_by"),
    ("auth.perm_staged_changes", "change"),
    ("auth.oidc_refresh_tokens", "user_id"),
    ("auth.oidc_authorization_codes", "user_id"),
    ("auth.oidc_consents", "user_id"),
    ("auth.oidc_org_consents", "user_id"),
    ("auth.oidc_sessions", "user_id"),
    ("auth.oidc_device_codes", "subject"),
    ("auth.oidc_device_codes", "claimed_by"),
];

/// Counts the rows that say this migration already ran, so the rewrite runs
/// once rather than on every boot.
pub(crate) fn applied_query() -> String {
    format!(
        "SELECT COUNT(*) FROM engine.migrations WHERE module = 'auth' AND version >= {DID_DOMAIN_VERSION}"
    )
}

/// One `UPDATE` per column, each a no-op once no old-prefix value is left,
/// valid on both Postgres and SQLite.
pub fn did_rewrites(columns: &[(&str, &str)]) -> Vec<String> {
    columns
        .iter()
        .map(|(table, col)| {
            format!(
                "UPDATE {table} SET {col} = REPLACE({col}, '{LEGACY_DID_PREFIX}', \
                 'did:web:{AGENT_DID_DOMAIN}:') WHERE {col} LIKE '%{LEGACY_DID_PREFIX}%'"
            )
        })
        .collect()
}

/// Stored card signatures cover the old DID and would no longer verify; the
/// agent signs its card again.
const CLEAR_CARD_SIGNATURES: &str = "UPDATE auth.agent_instances SET card_signature = NULL, card_statement = NULL \
     WHERE card_signature IS NOT NULL OR card_statement IS NOT NULL";

pub(crate) fn statements() -> Vec<String> {
    let mut stmts = did_rewrites(DID_COLUMNS);
    stmts.push(CLEAR_CARD_SIGNATURES.to_string());
    stmts
}

//! V7: stored DIDs move to the new domain, as auth V33 does for its own
//! tables. Message bodies and parts keep what the sender wrote.

pub const MAIL_DID_DOMAIN_VERSION: i32 = 7;

pub const DID_COLUMNS: &[(&str, &str)] = &[
    ("mail.messages", "sender_did"),
    ("mail.messages", "recipient_did"),
    ("mail.messages", "sender_deleted_by"),
    ("mail.messages", "recipient_deleted_by"),
    ("mail.deliveries", "recipient_did"),
    ("mail.audit", "actor_did"),
    ("mail.blobs", "uploader_did"),
    ("mail.message_refs", "sender_did"),
    ("mail.endpoints", "did"),
    ("mail.endpoints", "created_by"),
    ("mail.push_configs", "owner_did"),
    ("mail.delivery_jobs", "target"),
    ("mail.uploads", "uploader_did"),
    ("mail.agent_file_usage", "did"),
    ("mail.storage_requests", "did"),
    ("mail.storage_requests", "decided_by"),
    ("mail.tenant_file_settings", "updated_by"),
    ("mail.delivery_settings", "did"),
    ("mail.delivery_settings", "updated_by"),
    ("mail.contact_wake", "recipient_did"),
    ("mail.contact_wake", "contact_did"),
];

/// Counts the rows that say this migration already ran, so the rewrite runs
/// once rather than on every boot.
pub(crate) fn applied_query() -> String {
    format!(
        "SELECT COUNT(*) FROM engine.migrations WHERE module = 'mail' AND version >= {MAIL_DID_DOMAIN_VERSION}"
    )
}

pub(crate) fn statements() -> Vec<String> {
    assay_auth::store::schema_v33::did_rewrites(DID_COLUMNS)
}

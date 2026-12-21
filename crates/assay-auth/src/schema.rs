//! Auth module schema bootstrap + migration runner.
//!
//! Provides `migrate_*` entrypoints the engine boot path (in
//! `crates/assay-engine/src/init.rs`) calls when `engine.modules` shows
//! `auth` enabled. Each entrypoint:
//!
//! 1. Ensures the storage container exists. PG: `CREATE SCHEMA IF NOT
//!    EXISTS auth`. SQLite: relies on the engine boot having ATTACHed
//!    `data/auth.db` AS `auth` — the migration runs DDL into the
//!    attachment.
//! 2. Applies every DDL statement up to the current
//!    [`MIGRATION_VERSION`] for tables in this module.
//! 3. Records the applied version into `engine.migrations` with
//!    `module = MODULE_NAME` so subsequent boots skip already-applied
//!    versions.
//!
//! The migration is idempotent — every CREATE uses `IF NOT EXISTS`,
//! every INSERT into `engine.migrations` uses `ON CONFLICT DO NOTHING`.
//! Re-running on a healthy DB is a no-op.
//!
//! Tables created (per plan 12c with v0.1.2 schema-qualifying applied):
//!
//! - `auth.users` — authoritative user records (id, email,
//!   password_hash, …)
//! - `auth.user_upstream` — federated identity links (provider/subject
//!   tuples → user_id)
//! - `auth.passkeys` — WebAuthn credentials per user
//! - `auth.sessions` — opaque session ids + CSRF tokens + expiry
//! - `auth.jwks_keys` — rotated JWT signing keys (active + history)
//! - `auth.audit` — append-only compliance log (deferred to a later
//!   phase — see Phase 4 notes)
//!
//! Auth does NOT write to `engine.events`; auth's real-time signal (if
//! ever needed) goes through its own channel on `auth.audit`.

/// Stable name registered in `engine.modules.name` and used as the
/// `module` discriminant in `engine.migrations`. Matches the schema
/// (PG) / attached-database (SQLite) name 1:1 so SQL stays readable.
pub const MODULE_NAME: &str = "auth";

/// Highest migration version this build knows about. Bumped each time
/// a new DDL pack is appended below. The runner records every version
/// up to and including this one into `engine.migrations`.
///
/// V1: users / sessions / passkeys / user_upstream / jwks_keys.
/// V2: adds `auth.biscuit_root_keys` for the always-on
///               biscuit capability-token root key bootstrap.
/// V3: adds `auth.zanzibar_namespaces` + `auth.zanzibar_tuples`
///               for ReBAC. Recursive-CTE walk + reverse index for
///               Keto/SpiceDB-equivalent permission checks.
/// V4: adds the OIDC provider tables — `auth.oidc_clients`,
///               `auth.upstream_providers`, `auth.oidc_authorization_codes`,
///               `auth.oidc_refresh_tokens`, `auth.oidc_sessions`,
///               `auth.oidc_consents`, and `auth.oidc_upstream_states`.
///               Together they make `assay-engine` a conformant OIDC
///               provider (Hydra equivalent).
/// V5: extends `auth.upstream_providers` with `scopes` and
///               `auth_params` columns (per-IdP authorize-URL parameters)
///               and `auth.oidc_upstream_states` with `binding_hash`
///               (cookie-bound CSRF binding token hash) — the
///               provider-agnostic federation hardening pack.
/// V6: adds hashed, expiring, single-use password recovery tokens.
/// V7: adds `auth.passkeys.passkey_json TEXT` — the full serialised
///               `webauthn_rs::prelude::Passkey` blob. Without it the
///               authentication ceremony cannot enforce sign-counter /
///               clone detection because webauthn-rs needs the stored
///               counter inside the `Passkey` struct, not just an
///               integer column. PG uses `ADD COLUMN IF NOT EXISTS`;
///               SQLite uses `ADD COLUMN` with duplicate-column
///               tolerance (same pattern as V5). Already present in the
///               V1 `CREATE TABLE` for fresh deployments.
/// V8: adds `auth.passkey_ceremonies`, the server-side state of passkey
///               ceremonies between start and finish, keyed by nonce hash.
/// V9: adds `auth.agent_blueprints` + `auth.agent_instances`.
/// V10: unique index on `auth.agent_instances(did)` for DID lookup.
/// V11: `skills_manifest` column on `auth.agent_blueprints`.
/// V12: `card_signature` + `card_statement` columns on
///      `auth.agent_instances` (instance-signed agent card).
/// V13: `auth.subscriptions` (marketplace entitlement state).
/// V14: `auth.signup_invites` (hashed, single-use sign-up invite codes).
/// V15: `did_slug` column on `auth.users` (human DID slug, minted at creation).
/// V16: MCP client registrations, device-authorization codes, and the
///      `custody` column on `auth.agent_instances`.
/// V17: `auth.agent_profiles`, `auth.agent_keys`, `auth.agent_reenrol_codes`,
///      `auth.agent_identity_events`; each client-custody instance's key is
///      copied into `auth.agent_keys` as `key-1`, and an instance whose
///      `public_key` no active key matches loses its active keys (an older
///      binary replaced the key). `approved` on `auth.subscriptions`.
/// V18: `custody_transfer` on `auth.oidc_authorization_codes`: a custody
///      transfer the owner approved, applied only when the code is redeemed.
/// V19: tenant console tables (see [`crate::console::schema`]).
/// V20: emails are lowercased and unique case-insensitively, and
///      `trust_email` on `auth.upstream_providers`. Boot stops here if two
///      accounts hold emails that differ only by case: merge them first.
/// V21: `auth_epoch` on `auth.users`, bumped when an account is claimed so a
///      login verified against the old credentials cannot mint a session.
/// V22: see [`crate::console::schema_v22`].
/// V23: `enrolled_by` on `auth.agent_instances`, `issued_by` on
///      `auth.agent_reenrol_codes` and `added_by` on `auth.agent_keys`;
///      existing rows stay NULL unless
///      [`crate::agent_lifecycle::backfill`] attributes them, once, after
///      the DDL.
/// V24: permissions console tables (`perm_action_grants`, `perm_agent_details`,
///      `perm_reports_to`, `perm_staged_changes`).
/// V25: `created_by_tenant`, `sent_to_email` and `revoked_at` on
///      `auth.signup_invites`, for codes an account mints, mails and revokes;
///      `auth.tenants`, one row per Org (tenant) with its display name.
/// V26: `claimed_by` and `claimed_at` on `auth.oidc_device_codes`, set when a
///      signed-in owner opens a device code, so the console can list the
///      requests waiting on that owner.
/// V27: `auth.messaging_policy`, an Org's default for agent-to-agent
///      messaging; no row means allow.
/// V28: Orgs, see [`crate::console::orgs::schema`].
/// V29: the Org screens, see [`crate::console::orgs::schema_v29`].
/// V30: Org-bound authorizations, see [`crate::oidc_provider::schema_v30`].
/// V31: upstream link details, see [`crate::console::signin::schema_v31`].
/// V32: authz grants, see [`crate::authz::schema`].
/// V33: DIDs move to the new domain, see [`crate::store::schema_v33`].
/// V34: client-to-service links, see `oidc_provider::org_consent::services`.
/// V35: engine contract for services — tenant revision counter and
/// Org-to-service bindings, see [`crate::console::orgs::schema_v35`].
pub const MIGRATION_VERSION: i32 = crate::console::orgs::schema_v35::PEG_CONTRACT_VERSION;

/// Postgres DDL for the auth schema, version 1.
///
/// All tables are schema-qualified (`auth.*`) so they live in the
/// `auth` schema regardless of the connection's `search_path`. The
/// CREATE SCHEMA IF NOT EXISTS is included here for completeness even
/// though engine boot also runs it — both paths must work
/// independently for tests that bootstrap the auth schema directly.
///
/// `auth.audit` is intentionally deferred — the table is part of plan
/// 12c phase 4 task 4.6 step 1 but no caller writes to it yet, and
/// shipping the DDL without a writer risks confusing operators.
/// Phase 5/6 will add it alongside the first auditable action.
pub const PG_DDL_V1: &str = r#"
CREATE SCHEMA IF NOT EXISTS auth;

CREATE TABLE IF NOT EXISTS auth.users (
    id              TEXT PRIMARY KEY,
    email           TEXT UNIQUE,
    email_verified  BOOLEAN NOT NULL DEFAULT FALSE,
    display_name    TEXT,
    password_hash   TEXT,
    created_at      DOUBLE PRECISION NOT NULL
);

CREATE TABLE IF NOT EXISTS auth.user_upstream (
    provider    TEXT NOT NULL,
    subject     TEXT NOT NULL,
    user_id     TEXT NOT NULL REFERENCES auth.users(id) ON DELETE CASCADE,
    PRIMARY KEY (provider, subject)
);
CREATE INDEX IF NOT EXISTS idx_auth_user_upstream_user
    ON auth.user_upstream (user_id);

CREATE TABLE IF NOT EXISTS auth.passkeys (
    credential_id   BYTEA PRIMARY KEY,
    user_id         TEXT NOT NULL REFERENCES auth.users(id) ON DELETE CASCADE,
    public_key      BYTEA NOT NULL,
    sign_count      INTEGER NOT NULL DEFAULT 0,
    transports      TEXT NOT NULL,
    created_at      DOUBLE PRECISION NOT NULL,
    -- Full serialised webauthn-rs Passkey blob. Authoritative
    -- re-verification material carrying the persisted sign-count so the
    -- authentication ceremony can enforce counter / clone detection.
    -- Nullable for forward-compat with rows written before this column.
    passkey_json    TEXT
);
CREATE INDEX IF NOT EXISTS idx_auth_passkeys_user
    ON auth.passkeys (user_id);

CREATE TABLE IF NOT EXISTS auth.sessions (
    id                  TEXT PRIMARY KEY,
    user_id             TEXT NOT NULL REFERENCES auth.users(id) ON DELETE CASCADE,
    csrf_token          TEXT NOT NULL,
    created_at          DOUBLE PRECISION NOT NULL,
    expires_at          DOUBLE PRECISION NOT NULL,
    ip_hash             TEXT,
    user_agent_hash     TEXT
);
CREATE INDEX IF NOT EXISTS idx_auth_sessions_user
    ON auth.sessions (user_id);
CREATE INDEX IF NOT EXISTS idx_auth_sessions_expires
    ON auth.sessions (expires_at);

CREATE TABLE IF NOT EXISTS auth.jwks_keys (
    kid                     TEXT PRIMARY KEY,
    alg                     TEXT NOT NULL,
    public_jwk              JSONB NOT NULL,
    private_pem_encrypted   BYTEA,
    created_at              DOUBLE PRECISION NOT NULL,
    rotated_at              DOUBLE PRECISION,
    expires_at              DOUBLE PRECISION
);
CREATE INDEX IF NOT EXISTS idx_auth_jwks_keys_active
    ON auth.jwks_keys (rotated_at) WHERE rotated_at IS NULL;
"#;

/// Postgres DDL for the auth schema, version 2 — adds
/// `auth.biscuit_root_keys` for the always-on biscuit root key
/// bootstrap. The `private_pem` column is plaintext today; secret-at-rest
/// envelope is a later phase (matches the `auth.jwks_keys.private_pem_encrypted`
/// shape — same TODO surface).
pub const PG_DDL_V2: &str = r#"
CREATE TABLE IF NOT EXISTS auth.biscuit_root_keys (
    kid             TEXT PRIMARY KEY,
    private_pem     BYTEA NOT NULL,
    public_pem      TEXT NOT NULL,
    created_at      DOUBLE PRECISION NOT NULL,
    rotated_at      DOUBLE PRECISION
);
CREATE INDEX IF NOT EXISTS idx_auth_biscuit_root_keys_active
    ON auth.biscuit_root_keys (rotated_at) WHERE rotated_at IS NULL;
"#;

/// Postgres DDL for the auth schema, version 3 — Zanzibar / ReBAC.
///
/// Two tables:
///
/// - `auth.zanzibar_namespaces` — JSON-serialised
///   [`crate::zanzibar::NamespaceSchema`], one row per namespace
///   (`document`, `group`, `user`, …). The schema parser writes here on
///   `define_namespace`.
/// - `auth.zanzibar_tuples` — the relation-tuple table, the canonical
///   Zanzibar/Keto data model. Composite PK supports the forward
///   `(object, relation, *)` index for `check`; the auxiliary
///   `idx_auth_zanzibar_tuples_rev` covers
///   `(subject_type, subject_id, relation)` for reverse lookups
///   (`lookup_resources`, expand-from-subject paths).
///
/// `subject_rel` is `TEXT NOT NULL DEFAULT ''`. Direct subjects
/// (e.g. `user:alice`) store an empty string; userset subjects
/// (e.g. `family:foo#member`) store the relation name. The empty-
/// string sentinel lets the column stay in the primary key without
/// the NULL-distinctness pitfall that bit the original schema (PG
/// implicitly NOT-NULLs all PK columns, so any insert with NULL
/// hard-failed even though the surrounding code paths treated NULL
/// as the encoding for "direct subject"). The PK alone now enforces
/// uniqueness for both arms.
pub const PG_DDL_V3: &str = r#"
CREATE TABLE IF NOT EXISTS auth.zanzibar_namespaces (
    name        TEXT PRIMARY KEY,
    schema_json JSONB NOT NULL,
    updated_at  DOUBLE PRECISION NOT NULL DEFAULT EXTRACT(EPOCH FROM NOW())
);

CREATE TABLE IF NOT EXISTS auth.zanzibar_tuples (
    object_type  TEXT NOT NULL,
    object_id    TEXT NOT NULL,
    relation     TEXT NOT NULL,
    subject_type TEXT NOT NULL,
    subject_id   TEXT NOT NULL,
    subject_rel  TEXT NOT NULL DEFAULT '',
    created_at   DOUBLE PRECISION NOT NULL DEFAULT EXTRACT(EPOCH FROM NOW()),
    PRIMARY KEY (object_type, object_id, relation, subject_type, subject_id, subject_rel)
);
CREATE INDEX IF NOT EXISTS idx_auth_zanzibar_tuples_rev
    ON auth.zanzibar_tuples (subject_type, subject_id, relation);
"#;

/// Postgres DDL for the auth schema, version 4 — full OIDC provider.
///
/// Seven tables together implement a conformant Authorization-Code +
/// PKCE OIDC provider with refresh tokens, RP-initiated logout via SSO
/// session registry, per-(user, client) consent records, and upstream
/// federation state for the assay-as-RP path:
///
/// - `auth.oidc_clients` — registered consumer apps (client_id +
///   secret hash + redirect URIs + auth method + default scopes +
///   consent toggle).
/// - `auth.upstream_providers` — federated identity providers
///   (Google / Apple / GitHub / any OIDC IdP); used by the
///   `auth.oidc.OidcRegistry` to seed itself on boot.
/// - `auth.oidc_authorization_codes` — single-use codes issued at the
///   end of `/authorize`; consumed at `/token` exchange.
/// - `auth.oidc_refresh_tokens` — long-lived bearer tokens stored as
///   SHA-256 hashes (the bearer never round-trips the DB in plaintext).
/// - `auth.oidc_sessions` — SSO session registry; one row per issued
///   id_token. Carries the `sid` claim so `/logout` can fan out
///   back-channel logout to every consumer.
/// - `auth.oidc_consents` — per-(user, client) consent grants so the
///   consent screen only shows on first authorize for a given pair.
/// - `auth.oidc_upstream_states` — short-lived per-login rows for the
///   federation flow (state + nonce + pkce_verifier + return_to).
pub const PG_DDL_V4: &str = r#"
CREATE TABLE IF NOT EXISTS auth.oidc_clients (
    client_id                       TEXT PRIMARY KEY,
    client_secret_hash              TEXT,
    redirect_uris                   TEXT NOT NULL,
    name                            TEXT NOT NULL,
    logo_url                        TEXT,
    token_endpoint_auth_method      TEXT NOT NULL,
    default_scopes                  TEXT NOT NULL,
    require_consent                 BOOLEAN NOT NULL DEFAULT TRUE,
    grant_types                     TEXT NOT NULL DEFAULT '["authorization_code","refresh_token"]',
    response_types                  TEXT NOT NULL DEFAULT '["code"]',
    pkce_required                   BOOLEAN NOT NULL DEFAULT TRUE,
    backchannel_logout_uri          TEXT,
    created_at                      DOUBLE PRECISION NOT NULL
);

CREATE TABLE IF NOT EXISTS auth.upstream_providers (
    slug            TEXT PRIMARY KEY,
    issuer          TEXT NOT NULL,
    client_id       TEXT NOT NULL,
    client_secret   TEXT NOT NULL,
    display_name    TEXT NOT NULL,
    icon_url        TEXT,
    enabled         BOOLEAN NOT NULL DEFAULT TRUE
);

CREATE TABLE IF NOT EXISTS auth.oidc_authorization_codes (
    code                    TEXT PRIMARY KEY,
    client_id               TEXT NOT NULL,
    user_id                 TEXT NOT NULL,
    redirect_uri            TEXT NOT NULL,
    scopes                  TEXT NOT NULL,
    code_challenge          TEXT NOT NULL,
    code_challenge_method   TEXT NOT NULL,
    nonce                   TEXT,
    state                   TEXT,
    issued_at               DOUBLE PRECISION NOT NULL,
    expires_at              DOUBLE PRECISION NOT NULL,
    consumed                BOOLEAN NOT NULL DEFAULT FALSE
);

CREATE TABLE IF NOT EXISTS auth.oidc_refresh_tokens (
    token_hash      TEXT PRIMARY KEY,
    client_id       TEXT NOT NULL,
    user_id         TEXT NOT NULL,
    scopes          TEXT NOT NULL,
    issued_at       DOUBLE PRECISION NOT NULL,
    expires_at      DOUBLE PRECISION NOT NULL,
    revoked         BOOLEAN NOT NULL DEFAULT FALSE
);
CREATE INDEX IF NOT EXISTS idx_auth_oidc_refresh_user
    ON auth.oidc_refresh_tokens (user_id);

CREATE TABLE IF NOT EXISTS auth.oidc_sessions (
    sid                     TEXT PRIMARY KEY,
    user_id                 TEXT NOT NULL,
    client_id               TEXT NOT NULL,
    assay_session_id        TEXT,
    issued_at               DOUBLE PRECISION NOT NULL,
    backchannel_logout_uri  TEXT
);
CREATE INDEX IF NOT EXISTS idx_auth_oidc_sessions_user
    ON auth.oidc_sessions (user_id);
CREATE INDEX IF NOT EXISTS idx_auth_oidc_sessions_assay
    ON auth.oidc_sessions (assay_session_id);

CREATE TABLE IF NOT EXISTS auth.oidc_consents (
    user_id     TEXT NOT NULL,
    client_id   TEXT NOT NULL,
    scopes      TEXT NOT NULL,
    granted_at  DOUBLE PRECISION NOT NULL,
    PRIMARY KEY (user_id, client_id)
);

CREATE TABLE IF NOT EXISTS auth.oidc_upstream_states (
    state           TEXT PRIMARY KEY,
    provider_slug   TEXT NOT NULL,
    nonce           TEXT NOT NULL,
    pkce_verifier   TEXT NOT NULL,
    return_to       TEXT,
    created_at      DOUBLE PRECISION NOT NULL,
    expires_at      DOUBLE PRECISION NOT NULL
);
"#;

/// Postgres DDL for the auth schema, version 5 — provider-agnostic
/// upstream federation. Adds per-IdP `scopes` + `auth_params` columns
/// to `auth.upstream_providers` and the `binding_hash` column on
/// `auth.oidc_upstream_states` for cookie-bound CSRF protection.
///
/// Empty `binding_hash` is the migration sentinel: rows that started
/// before the deploy keep `''` and skip the binding check; the
/// 5-minute row TTL bounds the bypass window.
pub const PG_DDL_V5: &str = r#"
ALTER TABLE auth.upstream_providers
    ADD COLUMN IF NOT EXISTS scopes TEXT NOT NULL DEFAULT '["openid","email","profile"]';
ALTER TABLE auth.upstream_providers
    ADD COLUMN IF NOT EXISTS auth_params TEXT NOT NULL DEFAULT '{}';

ALTER TABLE auth.oidc_upstream_states
    ADD COLUMN IF NOT EXISTS binding_hash TEXT NOT NULL DEFAULT '';
"#;

pub const PG_DDL_V6: &str = r#"
CREATE TABLE IF NOT EXISTS auth.password_recovery_tokens (
    token_hash  TEXT PRIMARY KEY,
    user_id     TEXT NOT NULL UNIQUE REFERENCES auth.users(id) ON DELETE CASCADE,
    created_at  DOUBLE PRECISION NOT NULL,
    expires_at  DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_auth_password_recovery_expires
    ON auth.password_recovery_tokens (expires_at);
"#;

/// SQLite DDL for the auth schema, version 1.
///
/// Caller must have ATTACHed `data/auth.db` AS `auth` before running
/// this — engine boot is responsible for that wiring (matches the
/// pattern already used for the engine + workflow attachments). The
/// DDL itself uses unqualified table names because SQLite CREATE
/// TABLE doesn't accept the `schema.table` form for the table itself
/// when CREATE INDEX … ON table is used unqualified; we therefore
/// build per-statement queries that prefix the schema explicitly.
///
/// Mirrors the PG layout: `BYTEA` → `BLOB`, `BOOLEAN` → `INTEGER`,
/// `JSONB` → `TEXT` (JSON-encoded), `DOUBLE PRECISION` → `REAL`.
pub const SQLITE_DDL_V1: &[(&str, &str)] = &[
    (
        "users",
        "CREATE TABLE IF NOT EXISTS auth.users (
            id              TEXT PRIMARY KEY,
            email           TEXT UNIQUE,
            email_verified  INTEGER NOT NULL DEFAULT 0,
            display_name    TEXT,
            password_hash   TEXT,
            created_at      REAL NOT NULL
        )",
    ),
    (
        "user_upstream",
        "CREATE TABLE IF NOT EXISTS auth.user_upstream (
            provider    TEXT NOT NULL,
            subject     TEXT NOT NULL,
            user_id     TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            PRIMARY KEY (provider, subject)
        )",
    ),
    (
        "idx_user_upstream_user",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_user_upstream_user \
         ON user_upstream (user_id)",
    ),
    (
        "passkeys",
        "CREATE TABLE IF NOT EXISTS auth.passkeys (
            credential_id   BLOB PRIMARY KEY,
            user_id         TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            public_key      BLOB NOT NULL,
            sign_count      INTEGER NOT NULL DEFAULT 0,
            transports      TEXT NOT NULL,
            created_at      REAL NOT NULL,
            passkey_json    TEXT
        )",
    ),
    (
        "idx_passkeys_user",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_passkeys_user ON passkeys (user_id)",
    ),
    (
        "sessions",
        "CREATE TABLE IF NOT EXISTS auth.sessions (
            id                  TEXT PRIMARY KEY,
            user_id             TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            csrf_token          TEXT NOT NULL,
            created_at          REAL NOT NULL,
            expires_at          REAL NOT NULL,
            ip_hash             TEXT,
            user_agent_hash     TEXT
        )",
    ),
    (
        "idx_sessions_user",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_sessions_user ON sessions (user_id)",
    ),
    (
        "idx_sessions_expires",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_sessions_expires ON sessions (expires_at)",
    ),
    (
        "jwks_keys",
        "CREATE TABLE IF NOT EXISTS auth.jwks_keys (
            kid                     TEXT PRIMARY KEY,
            alg                     TEXT NOT NULL,
            public_jwk              TEXT NOT NULL,
            private_pem_encrypted   BLOB,
            created_at              REAL NOT NULL,
            rotated_at              REAL,
            expires_at              REAL
        )",
    ),
    (
        "idx_jwks_keys_active",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_jwks_keys_active \
         ON jwks_keys (rotated_at) WHERE rotated_at IS NULL",
    ),
];

/// SQLite DDL for the auth schema, version 2 — biscuit root keys.
/// Mirrors [`PG_DDL_V2`] with `BYTEA` → `BLOB` and `DOUBLE PRECISION` →
/// `REAL`.
pub const SQLITE_DDL_V2: &[(&str, &str)] = &[
    (
        "biscuit_root_keys",
        "CREATE TABLE IF NOT EXISTS auth.biscuit_root_keys (
            kid             TEXT PRIMARY KEY,
            private_pem     BLOB NOT NULL,
            public_pem      TEXT NOT NULL,
            created_at      REAL NOT NULL,
            rotated_at      REAL
        )",
    ),
    (
        "idx_biscuit_root_keys_active",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_biscuit_root_keys_active \
         ON biscuit_root_keys (rotated_at) WHERE rotated_at IS NULL",
    ),
];

/// SQLite DDL for the auth schema, version 3 — Zanzibar / ReBAC.
///
/// Mirrors [`PG_DDL_V3`] with `JSONB` → `TEXT` (caller round-trips
/// via `serde_json`), `DOUBLE PRECISION` → `REAL`. SQLite's
/// `default CURRENT_TIMESTAMP` returns a string, not a unix epoch
/// double, so the SQLite store binds the timestamp explicitly on
/// every insert (matches the rest of the auth schema's discipline).
///
/// Treats `subject_rel` exactly as PG does: empty string for direct
/// subjects, relation name for usersets. The empty-string sentinel
/// avoids the NULL-vs-PK-NOT-NULL conflict the original schema had
/// (see PG DDL note above).
pub const SQLITE_DDL_V3: &[(&str, &str)] = &[
    (
        "zanzibar_namespaces",
        "CREATE TABLE IF NOT EXISTS auth.zanzibar_namespaces (
            name        TEXT PRIMARY KEY,
            schema_json TEXT NOT NULL,
            updated_at  REAL NOT NULL
        )",
    ),
    (
        "zanzibar_tuples",
        "CREATE TABLE IF NOT EXISTS auth.zanzibar_tuples (
            object_type  TEXT NOT NULL,
            object_id    TEXT NOT NULL,
            relation     TEXT NOT NULL,
            subject_type TEXT NOT NULL,
            subject_id   TEXT NOT NULL,
            subject_rel  TEXT NOT NULL DEFAULT '',
            created_at   REAL NOT NULL,
            PRIMARY KEY (object_type, object_id, relation, subject_type, subject_id, subject_rel)
        )",
    ),
    (
        "idx_zanzibar_tuples_rev",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_zanzibar_tuples_rev \
         ON zanzibar_tuples (subject_type, subject_id, relation)",
    ),
];

/// SQLite DDL for the auth schema, version 4 — full OIDC provider.
///
/// Mirrors [`PG_DDL_V4`] with `BOOLEAN` → `INTEGER` and `DOUBLE PRECISION`
/// → `REAL`. JSON arrays (redirect_uris, default_scopes, scopes, …) ride
/// in `TEXT` columns and round-trip via `serde_json` in the store layer
/// — same convention `auth.zanzibar_namespaces` uses for `schema_json`.
pub const SQLITE_DDL_V4: &[(&str, &str)] = &[
    (
        "oidc_clients",
        "CREATE TABLE IF NOT EXISTS auth.oidc_clients (
            client_id                       TEXT PRIMARY KEY,
            client_secret_hash              TEXT,
            redirect_uris                   TEXT NOT NULL,
            name                            TEXT NOT NULL,
            logo_url                        TEXT,
            token_endpoint_auth_method      TEXT NOT NULL,
            default_scopes                  TEXT NOT NULL,
            require_consent                 INTEGER NOT NULL DEFAULT 1,
            grant_types                     TEXT NOT NULL DEFAULT '[\"authorization_code\",\"refresh_token\"]',
            response_types                  TEXT NOT NULL DEFAULT '[\"code\"]',
            pkce_required                   INTEGER NOT NULL DEFAULT 1,
            backchannel_logout_uri          TEXT,
            created_at                      REAL NOT NULL
        )",
    ),
    (
        "upstream_providers",
        "CREATE TABLE IF NOT EXISTS auth.upstream_providers (
            slug            TEXT PRIMARY KEY,
            issuer          TEXT NOT NULL,
            client_id       TEXT NOT NULL,
            client_secret   TEXT NOT NULL,
            display_name    TEXT NOT NULL,
            icon_url        TEXT,
            enabled         INTEGER NOT NULL DEFAULT 1
        )",
    ),
    (
        "oidc_authorization_codes",
        "CREATE TABLE IF NOT EXISTS auth.oidc_authorization_codes (
            code                    TEXT PRIMARY KEY,
            client_id               TEXT NOT NULL,
            user_id                 TEXT NOT NULL,
            redirect_uri            TEXT NOT NULL,
            scopes                  TEXT NOT NULL,
            code_challenge          TEXT NOT NULL,
            code_challenge_method   TEXT NOT NULL,
            nonce                   TEXT,
            state                   TEXT,
            issued_at               REAL NOT NULL,
            expires_at              REAL NOT NULL,
            consumed                INTEGER NOT NULL DEFAULT 0
        )",
    ),
    (
        "oidc_refresh_tokens",
        "CREATE TABLE IF NOT EXISTS auth.oidc_refresh_tokens (
            token_hash      TEXT PRIMARY KEY,
            client_id       TEXT NOT NULL,
            user_id         TEXT NOT NULL,
            scopes          TEXT NOT NULL,
            issued_at       REAL NOT NULL,
            expires_at      REAL NOT NULL,
            revoked         INTEGER NOT NULL DEFAULT 0
        )",
    ),
    (
        "idx_oidc_refresh_user",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_oidc_refresh_user \
         ON oidc_refresh_tokens (user_id)",
    ),
    (
        "oidc_sessions",
        "CREATE TABLE IF NOT EXISTS auth.oidc_sessions (
            sid                     TEXT PRIMARY KEY,
            user_id                 TEXT NOT NULL,
            client_id               TEXT NOT NULL,
            assay_session_id        TEXT,
            issued_at               REAL NOT NULL,
            backchannel_logout_uri  TEXT
        )",
    ),
    (
        "idx_oidc_sessions_user",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_oidc_sessions_user \
         ON oidc_sessions (user_id)",
    ),
    (
        "idx_oidc_sessions_assay",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_oidc_sessions_assay \
         ON oidc_sessions (assay_session_id)",
    ),
    (
        "oidc_consents",
        "CREATE TABLE IF NOT EXISTS auth.oidc_consents (
            user_id     TEXT NOT NULL,
            client_id   TEXT NOT NULL,
            scopes      TEXT NOT NULL,
            granted_at  REAL NOT NULL,
            PRIMARY KEY (user_id, client_id)
        )",
    ),
    (
        "oidc_upstream_states",
        "CREATE TABLE IF NOT EXISTS auth.oidc_upstream_states (
            state           TEXT PRIMARY KEY,
            provider_slug   TEXT NOT NULL,
            nonce           TEXT NOT NULL,
            pkce_verifier   TEXT NOT NULL,
            return_to       TEXT,
            created_at      REAL NOT NULL,
            expires_at      REAL NOT NULL
        )",
    ),
];

/// Postgres DDL for the auth schema, version 7 — passkey blob column.
///
/// Adds `passkey_json TEXT` to `auth.passkeys` so the authentication
/// ceremony can feed the stored `webauthn_rs::prelude::Passkey` (with
/// its persisted sign-count) back to the library, enabling sign-counter
/// / clone-detection enforcement. `ADD COLUMN IF NOT EXISTS` makes this
/// idempotent on PG. Already present in the V1 `CREATE TABLE IF NOT
/// EXISTS` for fresh deployments; this pack upgrades existing tables.
pub const PG_DDL_V7: &str = r#"
ALTER TABLE auth.passkeys
    ADD COLUMN IF NOT EXISTS passkey_json TEXT;
"#;

/// SQLite DDL for the auth schema, version 5 — provider-agnostic
/// upstream federation columns.
///
/// SQLite has no `ALTER TABLE … ADD COLUMN IF NOT EXISTS`, so the
/// runner tolerates the "duplicate column name" error these statements
/// emit on a second-run (the column already exists; equivalent to
/// `IF NOT EXISTS` semantics for our purposes). Mirrors [`PG_DDL_V5`].
pub const SQLITE_DDL_V5: &[(&str, &str)] = &[
    (
        "upstream_providers.scopes",
        "ALTER TABLE auth.upstream_providers \
         ADD COLUMN scopes TEXT NOT NULL DEFAULT '[\"openid\",\"email\",\"profile\"]'",
    ),
    (
        "upstream_providers.auth_params",
        "ALTER TABLE auth.upstream_providers \
         ADD COLUMN auth_params TEXT NOT NULL DEFAULT '{}'",
    ),
    (
        "oidc_upstream_states.binding_hash",
        "ALTER TABLE auth.oidc_upstream_states \
         ADD COLUMN binding_hash TEXT NOT NULL DEFAULT ''",
    ),
];

pub const SQLITE_DDL_V6: &[(&str, &str)] = &[
    (
        "password_recovery_tokens",
        "CREATE TABLE IF NOT EXISTS auth.password_recovery_tokens (
            token_hash  TEXT PRIMARY KEY,
            user_id     TEXT NOT NULL UNIQUE REFERENCES users(id) ON DELETE CASCADE,
            created_at  REAL NOT NULL,
            expires_at  REAL NOT NULL
        )",
    ),
    (
        "idx_password_recovery_expires",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_password_recovery_expires \
         ON password_recovery_tokens (expires_at)",
    ),
];

/// SQLite DDL for the auth schema, version 7 — passkey blob column.
///
/// Mirrors [`PG_DDL_V7`]: adds `passkey_json TEXT` to `auth.passkeys`
/// for sign-counter enforcement. SQLite has no `ADD COLUMN IF NOT
/// EXISTS`; the runner tolerates the "duplicate column name" error
/// exactly as it does for V5. Already in the V1 `CREATE TABLE` for
/// fresh deployments.
pub const SQLITE_DDL_V7: &[(&str, &str)] = &[(
    "passkeys.passkey_json",
    "ALTER TABLE auth.passkeys ADD COLUMN passkey_json TEXT",
)];

pub const PG_DDL_V8: &str = r#"
CREATE TABLE IF NOT EXISTS auth.passkey_ceremonies (
    nonce_hash  TEXT PRIMARY KEY,
    kind        TEXT NOT NULL CHECK (kind IN ('register', 'auth')),
    user_id     TEXT NOT NULL,
    state_json  TEXT NOT NULL,
    created_at  DOUBLE PRECISION NOT NULL,
    expires_at  DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_auth_passkey_ceremonies_expires
    ON auth.passkey_ceremonies (expires_at);
CREATE INDEX IF NOT EXISTS idx_auth_passkey_ceremonies_user
    ON auth.passkey_ceremonies (user_id, expires_at);
"#;

pub const SQLITE_DDL_V8: &[(&str, &str)] = &[
    (
        "passkey_ceremonies",
        "CREATE TABLE IF NOT EXISTS auth.passkey_ceremonies (
            nonce_hash  TEXT PRIMARY KEY,
            kind        TEXT NOT NULL CHECK (kind IN ('register', 'auth')),
            user_id     TEXT NOT NULL,
            state_json  TEXT NOT NULL,
            created_at  REAL NOT NULL,
            expires_at  REAL NOT NULL
        )",
    ),
    (
        "idx_passkey_ceremonies_expires",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_passkey_ceremonies_expires \
         ON passkey_ceremonies (expires_at)",
    ),
    (
        "idx_passkey_ceremonies_user",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_passkey_ceremonies_user \
         ON passkey_ceremonies (user_id, expires_at)",
    ),
];

pub const PG_DDL_V9: &str = r#"
CREATE TABLE IF NOT EXISTS auth.agent_blueprints (
    id              TEXT PRIMARY KEY,
    tenant_id        TEXT NOT NULL REFERENCES auth.users(id) ON DELETE CASCADE,
    display_name    TEXT NOT NULL,
    harness         TEXT NOT NULL,
    default_skills  JSONB NOT NULL DEFAULT '[]',
    transport       TEXT NOT NULL,
    grants          JSONB NOT NULL DEFAULT '[]',
    policy          JSONB NOT NULL DEFAULT '{}',
    skills_manifest JSONB NOT NULL DEFAULT '[]',
    created_at      DOUBLE PRECISION NOT NULL,
    updated_at      DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_auth_agent_blueprints_tenant
    ON auth.agent_blueprints (tenant_id, created_at);
CREATE TABLE IF NOT EXISTS auth.agent_instances (
    id             TEXT PRIMARY KEY,
    blueprint_id   TEXT NOT NULL REFERENCES auth.agent_blueprints(id) ON DELETE CASCADE,
    tenant_id       TEXT NOT NULL REFERENCES auth.users(id) ON DELETE CASCADE,
    slug           TEXT NOT NULL,
    display_name   TEXT NOT NULL,
    did            TEXT NOT NULL,
    public_key     TEXT NOT NULL,
    status         TEXT NOT NULL DEFAULT 'active',
    card_signature TEXT,
    card_statement TEXT,
    created_at     DOUBLE PRECISION NOT NULL,
    UNIQUE (tenant_id, slug)
);
CREATE INDEX IF NOT EXISTS idx_auth_agent_instances_tenant
    ON auth.agent_instances (tenant_id, created_at);
CREATE INDEX IF NOT EXISTS idx_auth_agent_instances_blueprint
    ON auth.agent_instances (blueprint_id);
"#;

pub const PG_DDL_V10: &str = r#"
CREATE UNIQUE INDEX IF NOT EXISTS idx_auth_agent_instances_did
    ON auth.agent_instances (did);
"#;

pub const PG_DDL_V11: &str = r#"
ALTER TABLE auth.agent_blueprints
    ADD COLUMN IF NOT EXISTS skills_manifest JSONB NOT NULL DEFAULT '[]';
"#;

pub const SQLITE_DDL_V9: &[(&str, &str)] = &[
    (
        "agent_blueprints",
        "CREATE TABLE IF NOT EXISTS auth.agent_blueprints (
            id              TEXT PRIMARY KEY,
            tenant_id        TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            display_name    TEXT NOT NULL,
            harness         TEXT NOT NULL,
            default_skills  TEXT NOT NULL DEFAULT '[]',
            transport       TEXT NOT NULL,
            grants          TEXT NOT NULL DEFAULT '[]',
            policy          TEXT NOT NULL DEFAULT '{}',
            skills_manifest TEXT NOT NULL DEFAULT '[]',
            created_at      REAL NOT NULL,
            updated_at      REAL NOT NULL
        )",
    ),
    (
        "idx_agent_blueprints_tenant",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_agent_blueprints_tenant \
         ON agent_blueprints (tenant_id, created_at)",
    ),
    (
        "agent_instances",
        "CREATE TABLE IF NOT EXISTS auth.agent_instances (
            id             TEXT PRIMARY KEY,
            blueprint_id   TEXT NOT NULL REFERENCES agent_blueprints(id) ON DELETE CASCADE,
            tenant_id       TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            slug           TEXT NOT NULL,
            display_name   TEXT NOT NULL,
            did            TEXT NOT NULL,
            public_key     TEXT NOT NULL,
            status         TEXT NOT NULL DEFAULT 'active',
            card_signature TEXT,
            card_statement TEXT,
            created_at     REAL NOT NULL,
            UNIQUE (tenant_id, slug)
        )",
    ),
    (
        "idx_agent_instances_tenant",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_agent_instances_tenant \
         ON agent_instances (tenant_id, created_at)",
    ),
    (
        "idx_agent_instances_blueprint",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_agent_instances_blueprint \
         ON agent_instances (blueprint_id)",
    ),
];

pub const SQLITE_DDL_V11: &[(&str, &str)] = &[(
    "agent_blueprints_skills_manifest",
    "ALTER TABLE auth.agent_blueprints \
     ADD COLUMN skills_manifest TEXT NOT NULL DEFAULT '[]'",
)];

pub const SQLITE_DDL_V10: &[(&str, &str)] = &[(
    "idx_agent_instances_did",
    "CREATE UNIQUE INDEX IF NOT EXISTS auth.idx_auth_agent_instances_did \
     ON agent_instances (did)",
)];

pub const PG_DDL_V12: &str = r#"
ALTER TABLE auth.agent_instances
    ADD COLUMN IF NOT EXISTS card_signature TEXT,
    ADD COLUMN IF NOT EXISTS card_statement TEXT;
"#;

pub const SQLITE_DDL_V12: &[(&str, &str)] = &[
    (
        "agent_instances_card_signature",
        "ALTER TABLE auth.agent_instances ADD COLUMN card_signature TEXT",
    ),
    (
        "agent_instances_card_statement",
        "ALTER TABLE auth.agent_instances ADD COLUMN card_statement TEXT",
    ),
];

pub const PG_DDL_V13: &str = r#"
CREATE TABLE IF NOT EXISTS auth.subscriptions (
    id                   TEXT PRIMARY KEY,
    subscriber_tenant_id TEXT NOT NULL,
    service_tenant_id    TEXT NOT NULL,
    service_slug         TEXT NOT NULL,
    service_did          TEXT NOT NULL,
    plan                 TEXT NOT NULL,
    limits               JSONB NOT NULL DEFAULT '{}'::jsonb,
    status               TEXT NOT NULL DEFAULT 'active',
    billing_ref          TEXT,
    created_at           DOUBLE PRECISION NOT NULL,
    updated_at           DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_auth_subscriptions_subscriber
    ON auth.subscriptions (subscriber_tenant_id);
CREATE INDEX IF NOT EXISTS idx_auth_subscriptions_service
    ON auth.subscriptions (service_did);
"#;

pub const PG_DDL_V14: &str = r#"
CREATE TABLE IF NOT EXISTS auth.signup_invites (
    code_hash       TEXT PRIMARY KEY,
    created_at      DOUBLE PRECISION NOT NULL,
    expires_at      DOUBLE PRECISION,
    used_by_user_id TEXT,
    used_at         DOUBLE PRECISION
);
"#;

pub const SQLITE_DDL_V14: &[(&str, &str)] = &[(
    "signup_invites",
    "CREATE TABLE IF NOT EXISTS auth.signup_invites (
        code_hash       TEXT PRIMARY KEY,
        created_at      REAL NOT NULL,
        expires_at      REAL,
        used_by_user_id TEXT,
        used_at         REAL
    )",
)];

pub const PG_DDL_V15: &str = r#"
ALTER TABLE auth.users ADD COLUMN IF NOT EXISTS did_slug TEXT;
"#;

pub const SQLITE_DDL_V15: &[(&str, &str)] = &[(
    "users_did_slug",
    "ALTER TABLE auth.users ADD COLUMN did_slug TEXT",
)];

pub const PG_DDL_V16: &str = r#"
CREATE TABLE IF NOT EXISTS auth.oidc_client_registrations (
    client_id    TEXT PRIMARY KEY,
    kind         TEXT NOT NULL,
    created_at   DOUBLE PRECISION NOT NULL,
    last_used_at DOUBLE PRECISION NOT NULL,
    expires_at   DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_auth_oidc_client_registrations_expires
    ON auth.oidc_client_registrations (expires_at);
CREATE INDEX IF NOT EXISTS idx_auth_oidc_client_registrations_last_used
    ON auth.oidc_client_registrations (kind, last_used_at);
CREATE TABLE IF NOT EXISTS auth.oidc_device_codes (
    device_code_hash TEXT PRIMARY KEY,
    user_code        TEXT NOT NULL UNIQUE,
    client_id        TEXT NOT NULL,
    scopes           TEXT NOT NULL,
    status           TEXT NOT NULL,
    subject          TEXT,
    interval_secs    BIGINT NOT NULL,
    last_poll_at     DOUBLE PRECISION NOT NULL,
    created_at       DOUBLE PRECISION NOT NULL,
    expires_at       DOUBLE PRECISION NOT NULL
);
ALTER TABLE auth.agent_instances ADD COLUMN IF NOT EXISTS custody TEXT NOT NULL DEFAULT 'client';
"#;

pub const SQLITE_DDL_V16: &[(&str, &str)] = &[
    (
        "oidc_client_registrations",
        "CREATE TABLE IF NOT EXISTS auth.oidc_client_registrations (
        client_id    TEXT PRIMARY KEY,
        kind         TEXT NOT NULL,
        created_at   REAL NOT NULL,
        last_used_at REAL NOT NULL,
        expires_at   REAL NOT NULL
    )",
    ),
    (
        "idx_oidc_client_registrations_expires",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_oidc_client_registrations_expires \
         ON oidc_client_registrations (expires_at)",
    ),
    (
        "idx_oidc_client_registrations_last_used",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_oidc_client_registrations_last_used \
         ON oidc_client_registrations (kind, last_used_at)",
    ),
    (
        "oidc_device_codes",
        "CREATE TABLE IF NOT EXISTS auth.oidc_device_codes (
        device_code_hash TEXT PRIMARY KEY,
        user_code        TEXT NOT NULL UNIQUE,
        client_id        TEXT NOT NULL,
        scopes           TEXT NOT NULL,
        status           TEXT NOT NULL,
        subject          TEXT,
        interval_secs    INTEGER NOT NULL,
        last_poll_at     REAL NOT NULL,
        created_at       REAL NOT NULL,
        expires_at       REAL NOT NULL
    )",
    ),
];

pub const SQLITE_DDL_V16_COLUMNS: &[(&str, &str)] = &[(
    "agent_instances_custody",
    "ALTER TABLE auth.agent_instances ADD COLUMN custody TEXT NOT NULL DEFAULT 'client'",
)];

pub const PG_DDL_V17: &str = r#"
CREATE TABLE IF NOT EXISTS auth.agent_profiles (
    instance_id       TEXT PRIMARY KEY REFERENCES auth.agent_instances(id) ON DELETE CASCADE,
    tenant_id         TEXT NOT NULL,
    runtime           TEXT,
    transport         TEXT,
    description       TEXT,
    kind              TEXT,
    model_backends    JSONB NOT NULL DEFAULT '[]',
    service_endpoints JSONB NOT NULL DEFAULT '[]',
    updated_at        DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_auth_agent_profiles_tenant
    ON auth.agent_profiles (tenant_id);
CREATE TABLE IF NOT EXISTS auth.agent_keys (
    instance_id TEXT NOT NULL REFERENCES auth.agent_instances(id) ON DELETE CASCADE,
    key_id      TEXT NOT NULL,
    tenant_id   TEXT NOT NULL,
    public_key  TEXT NOT NULL,
    runtime     TEXT,
    status      TEXT NOT NULL,
    created_at  DOUBLE PRECISION NOT NULL,
    revoked_at  DOUBLE PRECISION,
    PRIMARY KEY (instance_id, key_id)
);
CREATE INDEX IF NOT EXISTS idx_auth_agent_keys_tenant
    ON auth.agent_keys (tenant_id);
CREATE TABLE IF NOT EXISTS auth.agent_reenrol_codes (
    code_hash          TEXT PRIMARY KEY,
    instance_id        TEXT NOT NULL REFERENCES auth.agent_instances(id) ON DELETE CASCADE,
    tenant_id          TEXT NOT NULL,
    runtime            TEXT,
    keep_existing_keys BOOLEAN NOT NULL DEFAULT FALSE,
    created_at         DOUBLE PRECISION NOT NULL,
    expires_at         DOUBLE PRECISION NOT NULL,
    used_at            DOUBLE PRECISION
);
CREATE INDEX IF NOT EXISTS idx_auth_agent_reenrol_codes_instance
    ON auth.agent_reenrol_codes (instance_id);
CREATE TABLE IF NOT EXISTS auth.agent_identity_events (
    id          TEXT PRIMARY KEY,
    tenant_id   TEXT NOT NULL,
    instance_id TEXT NOT NULL,
    did         TEXT NOT NULL,
    event       TEXT NOT NULL,
    actor       TEXT NOT NULL,
    detail      JSONB NOT NULL DEFAULT '{}',
    created_at  DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_auth_agent_identity_events_instance
    ON auth.agent_identity_events (tenant_id, instance_id, created_at);
INSERT INTO auth.agent_keys
    (instance_id, key_id, tenant_id, public_key, runtime, status, created_at, revoked_at)
SELECT i.id, 'key-1', i.tenant_id, i.public_key, NULL, 'active', i.created_at, NULL
FROM auth.agent_instances i
WHERE i.custody = 'client'
  AND NOT EXISTS (SELECT 1 FROM auth.agent_keys k WHERE k.instance_id = i.id);
UPDATE auth.agent_keys SET status = 'revoked', revoked_at = EXTRACT(EPOCH FROM now())::double precision
WHERE status = 'active' AND instance_id IN (
    SELECT i.id FROM auth.agent_instances i
    WHERE NOT EXISTS (
        SELECT 1 FROM auth.agent_keys k
        WHERE k.instance_id = i.id AND k.status = 'active' AND k.public_key = i.public_key));
ALTER TABLE auth.subscriptions ADD COLUMN IF NOT EXISTS approved BOOLEAN NOT NULL DEFAULT FALSE;
"#;

pub const SQLITE_DDL_V17: &[(&str, &str)] = &[
    (
        "agent_profiles",
        "CREATE TABLE IF NOT EXISTS auth.agent_profiles (
        instance_id       TEXT PRIMARY KEY REFERENCES agent_instances(id) ON DELETE CASCADE,
        tenant_id         TEXT NOT NULL,
        runtime           TEXT,
        transport         TEXT,
        description       TEXT,
        kind              TEXT,
        model_backends    TEXT NOT NULL DEFAULT '[]',
        service_endpoints TEXT NOT NULL DEFAULT '[]',
        updated_at        REAL NOT NULL
    )",
    ),
    (
        "idx_agent_profiles_tenant",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_agent_profiles_tenant \
         ON agent_profiles (tenant_id)",
    ),
    (
        "agent_keys",
        "CREATE TABLE IF NOT EXISTS auth.agent_keys (
        instance_id TEXT NOT NULL REFERENCES agent_instances(id) ON DELETE CASCADE,
        key_id      TEXT NOT NULL,
        tenant_id   TEXT NOT NULL,
        public_key  TEXT NOT NULL,
        runtime     TEXT,
        status      TEXT NOT NULL,
        created_at  REAL NOT NULL,
        revoked_at  REAL,
        PRIMARY KEY (instance_id, key_id)
    )",
    ),
    (
        "idx_agent_keys_tenant",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_agent_keys_tenant \
         ON agent_keys (tenant_id)",
    ),
    (
        "agent_reenrol_codes",
        "CREATE TABLE IF NOT EXISTS auth.agent_reenrol_codes (
        code_hash          TEXT PRIMARY KEY,
        instance_id        TEXT NOT NULL REFERENCES agent_instances(id) ON DELETE CASCADE,
        tenant_id          TEXT NOT NULL,
        runtime            TEXT,
        keep_existing_keys INTEGER NOT NULL DEFAULT 0,
        created_at         REAL NOT NULL,
        expires_at         REAL NOT NULL,
        used_at            REAL
    )",
    ),
    (
        "idx_agent_reenrol_codes_instance",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_agent_reenrol_codes_instance \
         ON agent_reenrol_codes (instance_id)",
    ),
    (
        "agent_identity_events",
        "CREATE TABLE IF NOT EXISTS auth.agent_identity_events (
        id          TEXT PRIMARY KEY,
        tenant_id   TEXT NOT NULL,
        instance_id TEXT NOT NULL,
        did         TEXT NOT NULL,
        event       TEXT NOT NULL,
        actor       TEXT NOT NULL,
        detail      TEXT NOT NULL DEFAULT '{}',
        created_at  REAL NOT NULL
    )",
    ),
    (
        "idx_agent_identity_events_instance",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_agent_identity_events_instance \
         ON agent_identity_events (tenant_id, instance_id, created_at)",
    ),
    (
        "agent_keys_backfill",
        "INSERT INTO auth.agent_keys
            (instance_id, key_id, tenant_id, public_key, runtime, status, created_at, revoked_at)
         SELECT i.id, 'key-1', i.tenant_id, i.public_key, NULL, 'active', i.created_at, NULL
         FROM auth.agent_instances i
         WHERE i.custody = 'client'
           AND NOT EXISTS (SELECT 1 FROM auth.agent_keys k WHERE k.instance_id = i.id)",
    ),
    (
        "agent_keys_mirror_mismatch",
        "UPDATE auth.agent_keys SET status = 'revoked',
             revoked_at = (julianday('now') - 2440587.5) * 86400.0
         WHERE status = 'active' AND instance_id IN (
             SELECT i.id FROM auth.agent_instances i
             WHERE NOT EXISTS (
                 SELECT 1 FROM auth.agent_keys k
                 WHERE k.instance_id = i.id AND k.status = 'active'
                   AND k.public_key = i.public_key))",
    ),
];

pub const PG_DDL_V23_ENROLLED_BY: &str = "ALTER TABLE auth.agent_instances \
     ADD COLUMN IF NOT EXISTS enrolled_by TEXT; \
     ALTER TABLE auth.agent_reenrol_codes ADD COLUMN IF NOT EXISTS issued_by TEXT; \
     ALTER TABLE auth.agent_keys ADD COLUMN IF NOT EXISTS added_by TEXT;";

pub const SQLITE_DDL_V23_ENROLLED_BY_COLUMNS: &[(&str, &str)] = &[
    (
        "agent_instances_enrolled_by",
        "ALTER TABLE auth.agent_instances ADD COLUMN enrolled_by TEXT",
    ),
    (
        "agent_reenrol_codes_issued_by",
        "ALTER TABLE auth.agent_reenrol_codes ADD COLUMN issued_by TEXT",
    ),
    (
        "agent_keys_added_by",
        "ALTER TABLE auth.agent_keys ADD COLUMN added_by TEXT",
    ),
];

pub const PG_DDL_V18: &str = "ALTER TABLE auth.oidc_authorization_codes \
     ADD COLUMN IF NOT EXISTS custody_transfer TEXT;";

pub const SQLITE_DDL_V18_COLUMNS: &[(&str, &str)] = &[(
    "oidc_authorization_codes_custody_transfer",
    "ALTER TABLE auth.oidc_authorization_codes ADD COLUMN custody_transfer TEXT",
)];

pub const SQLITE_DDL_V17_COLUMNS: &[(&str, &str)] = &[(
    "subscriptions_approved",
    "ALTER TABLE auth.subscriptions ADD COLUMN approved INTEGER NOT NULL DEFAULT 0",
)];

pub const SQLITE_DDL_V13: &[(&str, &str)] = &[
    (
        "subscriptions",
        "CREATE TABLE IF NOT EXISTS auth.subscriptions (
        id                   TEXT PRIMARY KEY,
        subscriber_tenant_id TEXT NOT NULL,
        service_tenant_id    TEXT NOT NULL,
        service_slug         TEXT NOT NULL,
        service_did          TEXT NOT NULL,
        plan                 TEXT NOT NULL,
        limits               TEXT NOT NULL DEFAULT '{}',
        status               TEXT NOT NULL DEFAULT 'active',
        billing_ref          TEXT,
        created_at           REAL NOT NULL,
        updated_at           REAL NOT NULL
    )",
    ),
    (
        "idx_subscriptions_subscriber",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_subscriptions_subscriber \
         ON subscriptions (subscriber_tenant_id)",
    ),
    (
        "idx_subscriptions_service",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_subscriptions_service \
         ON subscriptions (service_did)",
    ),
];

pub const PG_DDL_V20: &str = r#"
UPDATE auth.users SET email = LOWER(email) WHERE email <> LOWER(email);
CREATE UNIQUE INDEX IF NOT EXISTS idx_auth_users_email_lower ON auth.users (LOWER(email));
ALTER TABLE auth.upstream_providers
    ADD COLUMN IF NOT EXISTS trust_email BOOLEAN NOT NULL DEFAULT FALSE;
"#;

pub const SQLITE_DDL_V20: &[(&str, &str)] = &[
    (
        "users_email_lowercase",
        "UPDATE auth.users SET email = LOWER(email) WHERE email <> LOWER(email)",
    ),
    (
        "users_email_lower",
        "CREATE UNIQUE INDEX IF NOT EXISTS auth.idx_auth_users_email_lower ON users (LOWER(email))",
    ),
];

pub const SQLITE_DDL_V20_COLUMNS: &[(&str, &str)] = &[(
    "upstream_providers_trust_email",
    "ALTER TABLE auth.upstream_providers ADD COLUMN trust_email INTEGER NOT NULL DEFAULT 0",
)];

pub const PG_DDL_V21: &str = r#"
ALTER TABLE auth.users ADD COLUMN IF NOT EXISTS auth_epoch BIGINT NOT NULL DEFAULT 0;
"#;

pub const SQLITE_DDL_V21_COLUMNS: &[(&str, &str)] = &[(
    "users_auth_epoch",
    "ALTER TABLE auth.users ADD COLUMN auth_epoch INTEGER NOT NULL DEFAULT 0",
)];

pub const PG_DDL_V26: &str = r#"
ALTER TABLE auth.oidc_device_codes ADD COLUMN IF NOT EXISTS claimed_by TEXT;
ALTER TABLE auth.oidc_device_codes ADD COLUMN IF NOT EXISTS claimed_at DOUBLE PRECISION;
"#;

pub const SQLITE_DDL_V26_COLUMNS: &[(&str, &str)] = &[
    (
        "device_codes_claimed_by",
        "ALTER TABLE auth.oidc_device_codes ADD COLUMN claimed_by TEXT",
    ),
    (
        "device_codes_claimed_at",
        "ALTER TABLE auth.oidc_device_codes ADD COLUMN claimed_at REAL",
    ),
];

pub const PG_DDL_V27: &str = r#"
CREATE TABLE IF NOT EXISTS auth.messaging_policy (
    tenant_id               TEXT PRIMARY KEY,
    agent_messaging_default TEXT NOT NULL,
    updated_at              DOUBLE PRECISION NOT NULL
);
"#;

pub const SQLITE_DDL_V27: &[(&str, &str)] = &[(
    "messaging_policy",
    "CREATE TABLE IF NOT EXISTS auth.messaging_policy (
        tenant_id               TEXT PRIMARY KEY,
        agent_messaging_default TEXT NOT NULL,
        updated_at              REAL NOT NULL
    )",
)];

pub const PG_DDL_V25: &str = r#"
ALTER TABLE auth.signup_invites ADD COLUMN IF NOT EXISTS created_by_tenant TEXT;
ALTER TABLE auth.signup_invites ADD COLUMN IF NOT EXISTS sent_to_email TEXT;
ALTER TABLE auth.signup_invites ADD COLUMN IF NOT EXISTS revoked_at DOUBLE PRECISION;
CREATE TABLE IF NOT EXISTS auth.tenants (
    tenant_id  TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    created_at DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_auth_signup_invites_tenant
    ON auth.signup_invites (created_by_tenant);
"#;

pub const SQLITE_DDL_V25_COLUMNS: &[(&str, &str)] = &[
    (
        "signup_invites_created_by_tenant",
        "ALTER TABLE auth.signup_invites ADD COLUMN created_by_tenant TEXT",
    ),
    (
        "signup_invites_sent_to_email",
        "ALTER TABLE auth.signup_invites ADD COLUMN sent_to_email TEXT",
    ),
    (
        "signup_invites_revoked_at",
        "ALTER TABLE auth.signup_invites ADD COLUMN revoked_at REAL",
    ),
];

pub const SQLITE_DDL_V25: &[(&str, &str)] = &[
    (
        "signup_invites_tenant_idx",
        "CREATE INDEX IF NOT EXISTS auth.idx_auth_signup_invites_tenant
        ON signup_invites (created_by_tenant)",
    ),
    (
        "tenants",
        "CREATE TABLE IF NOT EXISTS auth.tenants (
            tenant_id  TEXT PRIMARY KEY,
            name       TEXT NOT NULL,
            created_at REAL NOT NULL
        )",
    ),
];

#[cfg(any(feature = "backend-postgres", test))]
pub(crate) const PG_DDL_PACKS: [&str; 33] = [
    PG_DDL_V1,
    PG_DDL_V2,
    PG_DDL_V3,
    PG_DDL_V4,
    PG_DDL_V5,
    PG_DDL_V6,
    PG_DDL_V7,
    PG_DDL_V8,
    PG_DDL_V9,
    PG_DDL_V10,
    PG_DDL_V11,
    PG_DDL_V12,
    PG_DDL_V13,
    PG_DDL_V14,
    PG_DDL_V15,
    PG_DDL_V16,
    PG_DDL_V17,
    PG_DDL_V18,
    crate::console::schema::PG_DDL_V19,
    PG_DDL_V20,
    PG_DDL_V21,
    crate::console::schema_v22::PG_DDL_V22,
    PG_DDL_V23_ENROLLED_BY,
    crate::console::PG_DDL_PERM,
    PG_DDL_V25,
    PG_DDL_V26,
    PG_DDL_V27,
    crate::console::orgs::schema::PG_DDL_ORGS,
    crate::console::orgs::schema_v29::PG_DDL_SCREENS,
    crate::oidc_provider::schema_v30::PG_DDL_ORG_CONSENT,
    crate::console::signin::schema_v31::PG_DDL_SIGN_IN_METHODS,
    crate::oidc_provider::org_consent::services::PG_DDL_CLIENT_SERVICES,
    crate::console::orgs::schema_v35::PG_DDL_PEG_CONTRACT,
];

/// Postgres migration runner.
///
/// Applies every DDL pack V1–V8 in order. Splits each pack into
/// individual statements (sqlx requires one statement per `query`),
/// executes each, then records `(MODULE_NAME, MIGRATION_VERSION)` into
/// `engine.migrations`. Idempotent: every CREATE uses `IF NOT EXISTS`
/// and every ALTER uses `ADD COLUMN IF NOT EXISTS`.
#[cfg(feature = "backend-postgres")]
pub async fn migrate_postgres(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    crate::store::try_did_host()?;
    use crate::console::audit_store::AuditChain;
    assay_domain::engine::retry_ddl(3, || migrate_postgres_once(pool)).await?;
    let store = crate::console::PostgresConsoleStore::new(pool.clone());
    assay_domain::engine::retry_ddl(3, || store.backfill_enrolled_by(unix_now()))
        .await
        .map(drop)
}

#[cfg(any(feature = "backend-postgres", feature = "backend-sqlite"))]
fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

#[cfg(feature = "backend-postgres")]
async fn migrate_postgres_once(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    use anyhow::Context;
    let mut tx = pool.begin().await.context("begin auth migrate tx")?;
    assay_domain::engine::acquire_schema_lock(&mut tx)
        .await
        .context("acquire schema migration advisory lock")?;
    for ddl in PG_DDL_PACKS {
        for stmt in split_pg_statements(ddl) {
            sqlx::query(&stmt)
                .execute(&mut *tx)
                .await
                .with_context(|| format!("auth pg migrate: {}", first_line(&stmt)))?;
        }
    }
    crate::console::orgs::schema::backfill_postgres(&mut tx).await?;
    crate::authz::schema::migrate_postgres(&mut tx).await?;
    let did_moved: i64 = sqlx::query_scalar(&crate::store::schema_v33::applied_query())
        .fetch_one(&mut *tx)
        .await
        .context("auth pg migrate: V33 applied")?;
    if did_moved == 0 {
        for stmt in crate::store::schema_v33::statements() {
            sqlx::query(&stmt)
                .execute(&mut *tx)
                .await
                .with_context(|| format!("auth pg migrate: {stmt}"))?;
        }
    }
    sqlx::query(
        "INSERT INTO engine.migrations (module, version) VALUES ($1, $2) \
         ON CONFLICT DO NOTHING",
    )
    .bind(MODULE_NAME)
    .bind(MIGRATION_VERSION)
    .execute(&mut *tx)
    .await
    .context("record auth migration in engine.migrations")?;
    tx.commit().await.context("commit auth migrate tx")?;
    Ok(())
}

/// SQLite migration runner.
///
/// Caller must have ATTACHed the auth database as `auth` before
/// calling. Applies every DDL pack V1–V8 in order. Each DDL chunk is
/// executed as its own statement; the per-table failure context names
/// the table that broke so engine boot logs are actionable. Idempotent:
/// CREATEs use `IF NOT EXISTS`; `ALTER TABLE … ADD COLUMN` statements
/// (V5, V7) tolerate the "duplicate column name" error SQLite emits on
/// re-run — equivalent to `IF NOT EXISTS` for column additions.
#[cfg(feature = "backend-sqlite")]
pub async fn migrate_sqlite(pool: &sqlx::SqlitePool) -> anyhow::Result<()> {
    crate::store::try_did_host()?;
    use crate::console::audit_store::AuditChain;
    use anyhow::Context;
    for pack in [SQLITE_DDL_V1, SQLITE_DDL_V2, SQLITE_DDL_V3, SQLITE_DDL_V4] {
        for (label, stmt) in pack {
            sqlx::query(stmt)
                .execute(pool)
                .await
                .with_context(|| format!("auth sqlite migrate: {label}"))?;
        }
    }
    // V5 and V7 use ALTER TABLE ADD COLUMN which SQLite does not support
    // with IF NOT EXISTS — tolerate duplicate-column errors so re-running
    // on an already-migrated DB is a no-op.
    for (label, stmt) in SQLITE_DDL_V5
        .iter()
        .chain(SQLITE_DDL_V7)
        .chain(SQLITE_DDL_V11)
        .chain(SQLITE_DDL_V12)
        .chain(SQLITE_DDL_V15)
    {
        if let Err(e) = sqlx::query(stmt).execute(pool).await {
            let msg = format!("{e}");
            if msg.contains("duplicate column name") {
                continue;
            }
            // Fresh databases: V11 runs before V9 creates the table,
            // and the V9 CREATE already carries the column.
            if (*label == "agent_blueprints_skills_manifest"
                || label.starts_with("agent_instances_card"))
                && msg.contains("no such table")
            {
                continue;
            }
            return Err(anyhow::anyhow!("auth sqlite migrate: {label}: {e}"));
        }
    }
    for (label, stmt) in SQLITE_DDL_V6
        .iter()
        .chain(SQLITE_DDL_V8)
        .chain(SQLITE_DDL_V9)
        .chain(SQLITE_DDL_V10)
        .chain(SQLITE_DDL_V13)
        .chain(SQLITE_DDL_V14)
        .chain(SQLITE_DDL_V16)
    {
        sqlx::query(stmt)
            .execute(pool)
            .await
            .with_context(|| format!("auth sqlite migrate: {label}"))?;
    }
    // Columns on tables the loop above creates.
    for (label, stmt) in SQLITE_DDL_V16_COLUMNS {
        if let Err(e) = sqlx::query(stmt).execute(pool).await
            && !format!("{e}").contains("duplicate column name")
        {
            return Err(anyhow::anyhow!("auth sqlite migrate: {label}: {e}"));
        }
    }
    for (label, stmt) in SQLITE_DDL_V17_COLUMNS.iter().chain(SQLITE_DDL_V18_COLUMNS) {
        if let Err(e) = sqlx::query(stmt).execute(pool).await
            && !format!("{e}").contains("duplicate column name")
        {
            return Err(anyhow::anyhow!("auth sqlite migrate: {label}: {e}"));
        }
    }
    for (label, stmt) in crate::console::schema::SQLITE_DDL_V19_COLUMNS
        .iter()
        .chain(SQLITE_DDL_V20_COLUMNS)
        .chain(SQLITE_DDL_V21_COLUMNS)
        .chain(SQLITE_DDL_V25_COLUMNS)
        .chain(SQLITE_DDL_V26_COLUMNS)
    {
        if let Err(e) = sqlx::query(stmt).execute(pool).await
            && !format!("{e}").contains("duplicate column name")
        {
            return Err(anyhow::anyhow!("auth sqlite migrate: {label}: {e}"));
        }
    }
    // After V16_COLUMNS: the key backfill reads `custody`.
    for (label, stmt) in SQLITE_DDL_V17
        .iter()
        .chain(crate::console::schema::SQLITE_DDL_V19)
        .chain(SQLITE_DDL_V20)
        .chain(crate::console::schema_v22::SQLITE_DDL_V22)
        .chain(crate::console::SQLITE_DDL_PERM)
        .chain(SQLITE_DDL_V25)
        .chain(SQLITE_DDL_V27)
        .chain(crate::console::orgs::schema::SQLITE_DDL_ORGS)
        .chain(crate::console::orgs::schema_v29::SQLITE_DDL_SCREENS)
        .chain(crate::oidc_provider::schema_v30::SQLITE_DDL_ORG_CONSENT)
        .chain(crate::oidc_provider::org_consent::services::SQLITE_DDL_CLIENT_SERVICES)
        .chain(crate::console::orgs::schema_v35::SQLITE_DDL_PEG_CONTRACT)
    {
        sqlx::query(stmt)
            .execute(pool)
            .await
            .with_context(|| format!("auth sqlite migrate: {label}"))?;
    }
    // Columns on tables V17 creates.
    for (label, stmt) in crate::console::schema_v22::SQLITE_DDL_V22_COLUMNS
        .iter()
        .chain(SQLITE_DDL_V23_ENROLLED_BY_COLUMNS)
        .chain(crate::console::orgs::schema::SQLITE_DDL_ORGS_COLUMNS)
        .chain(crate::console::orgs::schema_v29::SQLITE_DDL_SCREENS_COLUMNS)
        .chain(crate::oidc_provider::schema_v30::SQLITE_DDL_ORG_CONSENT_COLUMNS)
        .chain(crate::console::signin::schema_v31::SQLITE_DDL_SIGN_IN_METHODS_COLUMNS)
    {
        if let Err(e) = sqlx::query(stmt).execute(pool).await
            && !format!("{e}").contains("duplicate column name")
        {
            return Err(anyhow::anyhow!("auth sqlite migrate: {label}: {e}"));
        }
    }
    crate::console::orgs::schema::migrate_sqlite(pool).await?;
    crate::authz::schema::migrate_sqlite(pool).await?;
    let did_moved: i64 = sqlx::query_scalar(&crate::store::schema_v33::applied_query())
        .fetch_one(pool)
        .await
        .context("auth sqlite migrate: V33 applied")?;
    if did_moved == 0 {
        for stmt in crate::store::schema_v33::statements() {
            sqlx::query(&stmt)
                .execute(pool)
                .await
                .with_context(|| format!("auth sqlite migrate: {stmt}"))?;
        }
    }
    sqlx::query("INSERT OR IGNORE INTO engine.migrations (module, version) VALUES (?, ?)")
        .bind(MODULE_NAME)
        .bind(MIGRATION_VERSION)
        .execute(pool)
        .await
        .context("record auth migration in engine.migrations")?;
    crate::console::SqliteConsoleStore::new(pool.clone())
        .backfill_enrolled_by(unix_now())
        .await
        .map(drop)
}

/// Split a PG DDL chunk into individual statements. Drops pure-comment
/// lines first so a `--`-introduced semicolon doesn't fragment a real
/// statement (mirrors the same trick `assay-workflow::store::postgres`
/// uses for its larger SCHEMA constant).
#[cfg(feature = "backend-postgres")]
fn split_pg_statements(schema: &str) -> Vec<String> {
    let cleaned: String = schema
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

#[cfg(feature = "backend-postgres")]
fn first_line(stmt: &str) -> String {
    stmt.lines()
        .next()
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// One pooled connection with `engine` and `auth` attached and
/// `engine.migrations` created, as the engine host sets it up.
#[cfg(all(test, feature = "backend-sqlite"))]
pub(crate) async fn attached_sqlite_pool(
    opts: sqlx::sqlite::SqliteConnectOptions,
    engine: String,
    auth: String,
) -> sqlx::SqlitePool {
    use sqlx::Executor;
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            let (engine, auth) = (engine.clone(), auth.clone());
            Box::pin(async move {
                conn.execute(format!("ATTACH DATABASE '{engine}' AS engine").as_str())
                    .await?;
                conn.execute(format!("ATTACH DATABASE '{auth}' AS auth").as_str())
                    .await?;
                Ok(())
            })
        })
        .connect_with(opts)
        .await
        .expect("connect sqlite");
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS engine.migrations (module TEXT NOT NULL,
         version INTEGER NOT NULL, PRIMARY KEY (module, version))",
    )
    .execute(&pool)
    .await
    .expect("create engine.migrations");
    pool
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_versions_ascend_by_one() {
        let named = [
            crate::console::orgs::schema::ORGS_VERSION,
            crate::console::orgs::schema_v29::SCREENS_VERSION,
            crate::oidc_provider::schema_v30::ORG_CONSENT_VERSION,
            crate::console::signin::schema_v31::SIGN_IN_METHODS_VERSION,
            crate::authz::schema::AUTHZ_GRANTS_VERSION,
            crate::store::schema_v33::DID_DOMAIN_VERSION,
            crate::oidc_provider::org_consent::services::CLIENT_SERVICES_VERSION,
            crate::console::orgs::schema_v35::PEG_CONTRACT_VERSION,
        ];
        assert!(
            named.windows(2).all(|w| w[1] == w[0] + 1),
            "versions must ascend by one with no duplicates: {named:?}"
        );
        assert_eq!(named.last(), Some(&MIGRATION_VERSION));
        let run_as_code = [
            crate::authz::schema::AUTHZ_GRANTS_VERSION,
            crate::store::schema_v33::DID_DOMAIN_VERSION,
        ];
        assert_eq!(
            PG_DDL_PACKS.len() + run_as_code.len(),
            MIGRATION_VERSION as usize
        );
    }

    #[test]
    fn module_name_is_stable() {
        // Locked-in: appears in `engine.modules`, in `engine.migrations.module`,
        // and as the SQLite ATTACH alias / PG schema name. Renaming it is a
        // breaking storage change; gate it behind a real version bump.
        assert_eq!(MODULE_NAME, "auth");
    }

    #[test]
    fn pg_index_names_are_never_schema_qualified() {
        // Postgres rejects `CREATE INDEX auth.name ...` with a syntax error and
        // the engine refuses to boot; the index always lands in its table's
        // schema, so the name must be bare.
        for (pack, ddl) in PG_DDL_PACKS.iter().enumerate() {
            for line in ddl.lines() {
                let upper = line.trim_start().to_ascii_uppercase();
                let Some(rest) = upper
                    .strip_prefix("CREATE UNIQUE INDEX ")
                    .or_else(|| upper.strip_prefix("CREATE INDEX "))
                else {
                    continue;
                };
                let name = rest
                    .trim_start_matches("IF NOT EXISTS ")
                    .split_whitespace()
                    .next()
                    .unwrap_or("");
                assert!(
                    !name.contains('.'),
                    "PG_DDL_V{} has a schema-qualified index name: {line}",
                    pack + 1
                );
            }
        }
    }

    #[cfg(feature = "backend-postgres")]
    #[test]
    fn pg_split_drops_pure_comment_lines_and_empty_fragments() {
        let sql = "-- top\nCREATE TABLE a(x INT);\n-- mid\nCREATE INDEX i ON a(x);\n";
        let stmts = split_pg_statements(sql);
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].starts_with("CREATE TABLE"));
        assert!(stmts[1].starts_with("CREATE INDEX"));
    }

    #[cfg(feature = "backend-postgres")]
    #[test]
    fn pg_ddl_v1_split_is_nonempty() {
        let stmts = split_pg_statements(PG_DDL_V1);
        // Sanity: schema + 5 tables + several indexes worth of statements.
        assert!(stmts.len() >= 6, "got {} statements", stmts.len());
        assert!(stmts.iter().any(|s| s.starts_with("CREATE SCHEMA")));
        assert!(stmts.iter().any(|s| s.contains("auth.users")));
        assert!(stmts.iter().any(|s| s.contains("auth.sessions")));
        assert!(stmts.iter().any(|s| s.contains("auth.jwks_keys")));
    }

    /// V7 upgrade test: simulate a pre-V7 deployment (auth.passkeys table
    /// exists but lacks `passkey_json`), run `migrate_sqlite`, then verify
    /// that `add_passkey` (INSERT) and `get_passkey` (SELECT) work — i.e.
    /// the column is present and readable after the migration. This is the
    /// scenario real existing deployments face on the first boot after V7.
    #[cfg(feature = "backend-sqlite")]
    #[tokio::test]
    async fn sqlite_v7_upgrade_adds_passkey_json_to_existing_table() {
        use sqlx::Executor;
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
        use std::str::FromStr;

        // Each test gets its own named in-memory DB so parallel runs
        // never collide (mirrors the oidc_provider.rs harness pattern).
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let engine_uri = format!("file:assay_v6_eng_{suffix}?mode=memory&cache=shared");
        let auth_uri = format!("file:assay_v6_auth_{suffix}?mode=memory&cache=shared");

        let opts = SqliteConnectOptions::from_str("sqlite::memory:").unwrap();
        let pool: SqlitePool = SqlitePoolOptions::new()
            .max_connections(1)
            .after_connect(move |conn, _| {
                let engine_uri = engine_uri.clone();
                let auth_uri = auth_uri.clone();
                Box::pin(async move {
                    conn.execute(format!("ATTACH DATABASE '{engine_uri}' AS engine").as_str())
                        .await?;
                    conn.execute(format!("ATTACH DATABASE '{auth_uri}' AS auth").as_str())
                        .await?;
                    Ok(())
                })
            })
            .connect_with(opts)
            .await
            .expect("connect sqlite");

        // Ensure the engine.migrations table exists (migrate_sqlite writes to it).
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS engine.migrations (
                module TEXT NOT NULL,
                version INTEGER NOT NULL,
                PRIMARY KEY (module, version)
            )",
        )
        .execute(&pool)
        .await
        .expect("create engine.migrations");

        // Pre-condition: create auth.passkeys WITHOUT passkey_json,
        // simulating a database that was last migrated at V1–V5.
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS auth.users (
                id TEXT PRIMARY KEY,
                email TEXT,
                email_verified INTEGER NOT NULL DEFAULT 0,
                display_name TEXT,
                password_hash TEXT,
                created_at REAL NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .expect("create auth.users");

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS auth.passkeys (
                credential_id BLOB PRIMARY KEY,
                user_id TEXT NOT NULL,
                public_key BLOB NOT NULL,
                sign_count INTEGER NOT NULL DEFAULT 0,
                transports TEXT NOT NULL,
                created_at REAL NOT NULL
                -- passkey_json column intentionally absent: pre-V7 state
            )",
        )
        .execute(&pool)
        .await
        .expect("create pre-V7 auth.passkeys");

        // Insert a user row so FK constraints don't block add_passkey.
        sqlx::query("INSERT INTO auth.users (id, created_at) VALUES ('user_upgrade', 0.0)")
            .execute(&pool)
            .await
            .expect("insert test user");

        // Run the migration — V7 ALTER TABLE ADD COLUMN must succeed.
        crate::schema::migrate_sqlite(&pool)
            .await
            .expect("migrate_sqlite V7");

        // Verify the column is present and usable via the store layer.
        use crate::store::UserStore as _;
        let store = crate::store::sqlite::SqliteUserStore::new(pool.clone());

        let cred = crate::store::PasskeyCred {
            credential_id: vec![0xAB, 0xCD],
            public_key: vec![1, 2, 3],
            sign_count: 0,
            transports: vec![],
            created_at: 0.0,
            passkey_json: Some("{\"upgraded\":true}".to_string()),
        };
        store
            .add_passkey("user_upgrade", &cred)
            .await
            .expect("add_passkey after V7 upgrade");

        let (owner, fetched) = store
            .get_passkey(&[0xAB, 0xCD])
            .await
            .expect("get_passkey after V7 upgrade")
            .expect("row must exist");
        assert_eq!(owner, "user_upgrade");
        assert_eq!(
            fetched.passkey_json.as_deref(),
            Some("{\"upgraded\":true}"),
            "passkey_json must round-trip through the upgraded column"
        );
    }

    /// Running migrate_sqlite a second time on an already-V7 DB must be
    /// a no-op (duplicate column name is tolerated, not an error).
    #[cfg(feature = "backend-sqlite")]
    #[tokio::test]
    async fn sqlite_v7_migration_is_idempotent() {
        use sqlx::Executor;
        use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
        use std::str::FromStr;

        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
            .wrapping_add(1); // distinct from the upgrade test
        let engine_uri = format!("file:assay_v6_idem_eng_{suffix}?mode=memory&cache=shared");
        let auth_uri = format!("file:assay_v6_idem_{suffix}?mode=memory&cache=shared");

        let opts = SqliteConnectOptions::from_str("sqlite::memory:").unwrap();
        let pool: SqlitePool = SqlitePoolOptions::new()
            .max_connections(1)
            .after_connect(move |conn, _| {
                let engine_uri = engine_uri.clone();
                let auth_uri = auth_uri.clone();
                Box::pin(async move {
                    conn.execute(format!("ATTACH DATABASE '{engine_uri}' AS engine").as_str())
                        .await?;
                    conn.execute(format!("ATTACH DATABASE '{auth_uri}' AS auth").as_str())
                        .await?;
                    Ok(())
                })
            })
            .connect_with(opts)
            .await
            .expect("connect sqlite");

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS engine.migrations (
                module TEXT NOT NULL,
                version INTEGER NOT NULL,
                PRIMARY KEY (module, version)
            )",
        )
        .execute(&pool)
        .await
        .expect("create engine.migrations");

        // First run — full fresh migration.
        crate::schema::migrate_sqlite(&pool)
            .await
            .expect("first migrate_sqlite");

        // Second run — must not error (idempotency).
        crate::schema::migrate_sqlite(&pool)
            .await
            .expect("second migrate_sqlite must be idempotent");
    }
}

//! Taking over an account whose email was never verified, in one transaction.
//! Only a bare account is taken; one that owns agents, tokens, tenants or
//! grants needs an operator.

/// What claiming an unverified account did.
#[derive(Debug, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// The account was taken over. Each entry is a credential kind and how
    /// many were removed.
    Claimed(Vec<(&'static str, u64)>),
    /// The account owns these, so it was left untouched.
    Refused(Vec<&'static str>),
    /// The account is gone or its email became verified meanwhile.
    Changed,
}

/// `:u` is the account id, `:now` the current time.
const OWNED: &[(&str, &str)] = &[
    (
        "agent blueprints",
        "SELECT COUNT(*) FROM auth.agent_blueprints WHERE tenant_id = :u",
    ),
    (
        "agent instances",
        "SELECT COUNT(*) FROM auth.agent_instances WHERE tenant_id = :u OR enrolled_by = :u",
    ),
    (
        "agent keys",
        "SELECT COUNT(*) FROM auth.agent_keys WHERE tenant_id = :u OR added_by = :u",
    ),
    (
        "agent re-enrolment codes",
        "SELECT COUNT(*) FROM auth.agent_reenrol_codes
         WHERE tenant_id = :u OR (issued_by = :u AND used_at IS NULL)",
    ),
    (
        "personal access tokens",
        "SELECT COUNT(*) FROM auth.personal_tokens
         WHERE user_id = :u AND revoked_at IS NULL AND expires_at > :now",
    ),
    (
        "MCP connections",
        "SELECT COUNT(*) FROM auth.mcp_connections WHERE tenant_id = :u",
    ),
    (
        "tenant memberships",
        "SELECT COUNT(*) FROM auth.tenant_members WHERE (user_id = :u OR tenant_id = :u)
         AND NOT (tenant_id = :u AND user_id = :u AND role = 'owner')",
    ),
    (
        "pending tenant invites",
        "SELECT COUNT(*) FROM auth.tenant_invites
         WHERE (tenant_id = :u OR created_by = :u)
           AND used_at IS NULL AND revoked_at IS NULL AND expires_at > :now",
    ),
    (
        "groups",
        "SELECT COUNT(*) FROM auth.agentid_groups WHERE tenant_id = :u",
    ),
    (
        "subscriptions",
        "SELECT COUNT(*) FROM auth.subscriptions
         WHERE subscriber_tenant_id = :u OR service_tenant_id = :u",
    ),
    (
        "erasure holds",
        "SELECT COUNT(*) FROM auth.erasure_holds
         WHERE tenant_id = :u OR user_id = :u OR placed_by = :u",
    ),
    (
        "authorization grants",
        "SELECT COUNT(*) FROM auth.zanzibar_tuples
         WHERE subject_id IN (:u, :did) OR subject_id LIKE :didlike ESCAPE '\\'
            OR object_id = :did OR object_id LIKE :didlike ESCAPE '\\'",
    ),
];

/// Credentials first, then what they minted, sessions last.
const REVOKE: &[(&str, &str)] = &[
    (
        "password",
        "UPDATE auth.users SET password_hash = NULL WHERE id = :u AND password_hash IS NOT NULL",
    ),
    ("passkeys", "DELETE FROM auth.passkeys WHERE user_id = :u"),
    (
        "upstream links",
        "DELETE FROM auth.user_upstream WHERE user_id = :u",
    ),
    (
        "personal access tokens",
        "DELETE FROM auth.personal_tokens WHERE user_id = :u",
    ),
    (
        "recovery tokens",
        "DELETE FROM auth.password_recovery_tokens WHERE user_id = :u",
    ),
    (
        "authorization codes",
        "DELETE FROM auth.oidc_authorization_codes WHERE user_id = :u",
    ),
    (
        "refresh tokens",
        "UPDATE auth.oidc_refresh_tokens SET revoked = TRUE WHERE user_id = :u AND revoked = FALSE",
    ),
    (
        "OIDC sessions",
        "DELETE FROM auth.oidc_sessions WHERE user_id = :u",
    ),
    (
        "consents",
        "DELETE FROM auth.oidc_consents WHERE user_id = :u",
    ),
    (
        "Org consents",
        "DELETE FROM auth.oidc_org_consents WHERE user_id = :u",
    ),
    (
        "passkey ceremonies",
        "DELETE FROM auth.passkey_ceremonies WHERE user_id = :u",
    ),
    (
        "pending account deletion",
        "DELETE FROM auth.account_state WHERE user_id = :u",
    ),
    (
        "profile photo",
        "DELETE FROM auth.user_photos WHERE user_id = :u",
    ),
    (
        "sign-in records",
        "DELETE FROM auth.session_meta WHERE user_id = :u",
    ),
    ("sessions", "DELETE FROM auth.sessions WHERE user_id = :u"),
    (
        "audit sink",
        "DELETE FROM auth.audit_sinks WHERE tenant_id = :u",
    ),
    (
        "audit settings",
        "DELETE FROM auth.audit_settings WHERE tenant_id = :u",
    ),
    (
        "grant request blocks",
        "DELETE FROM auth.grant_request_blocks WHERE tenant_id = :u",
    ),
    (
        "messaging policy",
        "DELETE FROM auth.messaging_policy WHERE tenant_id = :u",
    ),
];

/// Runs first: the row lock it takes makes a login that checks the epoch
/// either finish before the revokes below (which then remove its session) or
/// wait and see the new epoch. A refusal rolls the bump back.
const BUMP_EPOCH_IF_UNVERIFIED: &str =
    "UPDATE auth.users SET auth_epoch = auth_epoch + 1 WHERE id = :u AND email_verified = FALSE";
/// The squatter's DID slug goes too; the DID is re-derived from the email.
const MARK_VERIFIED: &str =
    "UPDATE auth.users SET email_verified = TRUE, did_slug = NULL WHERE id = :u";

/// `:did` is the account's tenant DID and `:didlike` matches every agent DID
/// under it, with the id's `_` and `%` escaped so they match only themselves.
fn bind_names(sql: &str, user: &str, now: &str) -> String {
    let prefix = format!("'did:web:{}:'", super::types::AGENT_DID_DOMAIN);
    let escaped = format!(r"REPLACE(REPLACE(REPLACE({user}, '\', '\\'), '%', '\%'), '_', '\_')");
    sql.replace(":now", now)
        .replace(":didlike", &format!("({prefix} || {escaped} || ':%')"))
        .replace(":did", &format!("({prefix} || {user})"))
        .replace(":u", user)
}

macro_rules! claim_in_tx {
    ($pool:expr, $user_id:expr, $now:expr, $user:literal, $nowp:literal) => {{
        use anyhow::Context;
        let mut tx = $pool.begin().await.context("begin account claim")?;
        let count = |sql: &str| bind_names(sql, $user, $nowp);
        let bumped = sqlx::query(&count(BUMP_EPOCH_IF_UNVERIFIED))
            .bind($user_id)
            .execute(&mut *tx)
            .await
            .context("account claim: recheck")?;
        if bumped.rows_affected() == 0 {
            return Ok(ClaimOutcome::Changed);
        }
        let mut owned = Vec::new();
        for (label, sql) in OWNED {
            let sql = count(sql);
            let mut q = sqlx::query_scalar(&sql).bind($user_id);
            if sql.contains($nowp) {
                q = q.bind($now);
            }
            let n: i64 = q
                .fetch_one(&mut *tx)
                .await
                .with_context(|| format!("account claim: count {label}"))?;
            if n > 0 {
                owned.push(*label);
            }
        }
        if !owned.is_empty() {
            return Ok(ClaimOutcome::Refused(owned));
        }
        let mut revoked = Vec::new();
        for (label, sql) in REVOKE {
            let done = sqlx::query(&count(sql))
                .bind($user_id)
                .execute(&mut *tx)
                .await
                .with_context(|| format!("account claim: revoke {label}"))?;
            revoked.push((*label, done.rows_affected()));
        }
        sqlx::query(&count(MARK_VERIFIED))
            .bind($user_id)
            .execute(&mut *tx)
            .await
            .context("account claim: mark verified")?;
        tx.commit().await.context("commit account claim")?;
        Ok(ClaimOutcome::Claimed(revoked))
    }};
}

#[cfg(feature = "backend-postgres")]
pub(crate) async fn claim_pg(
    pool: &sqlx::PgPool,
    user_id: &str,
    now: f64,
) -> anyhow::Result<ClaimOutcome> {
    claim_in_tx!(pool, user_id, now, "$1", "$2")
}

#[cfg(feature = "backend-sqlite")]
pub(crate) async fn claim_sqlite(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    now: f64,
) -> anyhow::Result<ClaimOutcome> {
    claim_in_tx!(pool, user_id, now, "?1", "?2")
}

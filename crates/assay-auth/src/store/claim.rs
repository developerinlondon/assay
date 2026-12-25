//! Taking over an account whose email was never verified, in one transaction.
//! A grant referencing the account requires operator review.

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

const OWNED: &[(&str, &str)] = &[(
    "authorization grants",
    "SELECT COUNT(*) FROM auth.zanzibar_tuples WHERE subject_id = :u OR object_id = :u",
)];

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
        "passkey ceremonies",
        "DELETE FROM auth.passkey_ceremonies WHERE user_id = :u",
    ),
    ("sessions", "DELETE FROM auth.sessions WHERE user_id = :u"),
];

/// Runs first: the row lock it takes makes a login that checks the epoch
/// either finish before the revokes below (which then remove its session) or
/// wait and see the new epoch. A refusal rolls the bump back.
const BUMP_EPOCH_IF_UNVERIFIED: &str =
    "UPDATE auth.users SET auth_epoch = auth_epoch + 1 WHERE id = :u AND email_verified = FALSE";
const MARK_VERIFIED: &str = "UPDATE auth.users SET email_verified = TRUE WHERE id = :u";

macro_rules! claim_in_tx {
    ($pool:expr, $user_id:expr, $user:literal) => {{
        use anyhow::Context;
        let mut tx = $pool.begin().await.context("begin account claim")?;
        let count = |sql: &str| sql.replace(":u", $user);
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
            let q = sqlx::query_scalar(&sql).bind($user_id);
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
pub(crate) async fn claim_pg(pool: &sqlx::PgPool, user_id: &str) -> anyhow::Result<ClaimOutcome> {
    claim_in_tx!(pool, user_id, "$1")
}

#[cfg(feature = "backend-sqlite")]
pub(crate) async fn claim_sqlite(
    pool: &sqlx::SqlitePool,
    user_id: &str,
) -> anyhow::Result<ClaimOutcome> {
    claim_in_tx!(pool, user_id, "?1")
}

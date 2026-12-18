//! What an upstream sign-in does when a local account already holds its email.
//!
//! Only an upstream trusted to verify addresses may link by email. A verified
//! local account is then the same person; an unverified one proves nothing
//! about who registered it, so a bare one is taken over and stripped of every
//! prior way in, and one that owns more is left for an operator.

use crate::AuthCtx;
use crate::store::{ClaimOutcome, User};

/// What the callback does with the upstream identity.
#[derive(Debug)]
pub enum EmailOwner {
    /// No local account holds the email: create one.
    Nobody,
    /// Link the upstream identity to this account.
    Link(User),
    /// Leave the account alone and show this page.
    Refuse(Refusal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The upstream did not verify the email.
    Unverified,
    /// The upstream is not trusted to vouch for emails.
    UntrustedProvider,
    /// The unverified account owns more than its credentials.
    AccountOwnsResources,
}

impl Refusal {
    pub fn page(self) -> &'static str {
        match self {
            Refusal::Unverified => {
                "An account already uses this email address, and your sign-in \
                 provider has not verified that the address is yours. Verify the \
                 address with your provider, then sign in again."
            }
            Refusal::UntrustedProvider => {
                "An account already uses this email address. Sign in the way you \
                 created that account."
            }
            Refusal::AccountOwnsResources => {
                "An account already uses this email address and holds agents, \
                 tokens or memberships. Contact the operator of this service to \
                 recover it."
            }
        }
    }
}

/// The upstream identity being matched.
pub struct Upstream<'a> {
    pub provider: &'a str,
    pub subject: &'a str,
    pub email: Option<&'a str>,
    pub email_verified: bool,
    pub trust_email: bool,
}

/// Decide which local account, if any, the upstream identity belongs to,
/// taking over a bare unverified account when the email is proven.
pub async fn resolve_email_owner(
    ctx: &AuthCtx,
    upstream: &Upstream<'_>,
    now: f64,
) -> anyhow::Result<EmailOwner> {
    let Some(email) = upstream.email.filter(|e| !e.is_empty()) else {
        return Ok(EmailOwner::Nobody);
    };
    let Some(user) = ctx.users.get_user_by_email(email).await? else {
        return Ok(EmailOwner::Nobody);
    };
    let refuse = |reason: Refusal| {
        audit(upstream, &user.id, "refused", &format!("{reason:?}"));
        Ok(EmailOwner::Refuse(reason))
    };
    if !upstream.email_verified {
        return refuse(Refusal::Unverified);
    }
    if !upstream.trust_email {
        return refuse(Refusal::UntrustedProvider);
    }
    if user.email_verified {
        audit(upstream, &user.id, "linked", "verified email on both sides");
        return Ok(EmailOwner::Link(user));
    }
    match ctx.users.claim_unverified_account(&user.id, now).await? {
        ClaimOutcome::Claimed(revoked) => {
            let counts: serde_json::Map<String, serde_json::Value> = revoked
                .iter()
                .map(|(kind, n)| (kind.to_string(), (*n).into()))
                .collect();
            let listed = revoked
                .iter()
                .map(|(kind, n)| format!("{kind}={n}"))
                .collect::<Vec<_>>()
                .join(",");
            audit(upstream, &user.id, "claimed", &listed);
            chain_claim(ctx, upstream, &user.id, counts).await;
            let user = ctx.users.get_user_by_id(&user.id).await?.unwrap_or(user);
            Ok(EmailOwner::Link(user))
        }
        ClaimOutcome::Refused(owned) => {
            audit(upstream, &user.id, "refused", &owned.join(","));
            Ok(EmailOwner::Refuse(Refusal::AccountOwnsResources))
        }
        ClaimOutcome::Changed => {
            anyhow::bail!("account {} changed while it was being claimed", user.id)
        }
    }
}

/// The takeover in the account's own audit chain: who claimed it through
/// which provider, and how many of each credential were revoked.
async fn chain_claim(
    ctx: &AuthCtx,
    upstream: &Upstream<'_>,
    user_id: &str,
    revoked: serde_json::Map<String, serde_json::Value>,
) {
    #[cfg(feature = "auth-zanzibar")]
    {
        use crate::console::routes::audit::{Event, record};
        let user = format!("user:{user_id}");
        record(
            ctx,
            Event::new(user_id, "account", "account.claimed", &user)
                .source("system")
                .subject(&user)
                .detail(serde_json::json!({
                    "provider": upstream.provider,
                    "revoked": revoked,
                })),
        )
        .await;
    }
    #[cfg(not(feature = "auth-zanzibar"))]
    let _ = (ctx, upstream, user_id, revoked);
}

fn audit(upstream: &Upstream<'_>, user_id: &str, outcome: &str, detail: &str) {
    tracing::warn!(
        target: "assay_auth::audit",
        action = "upstream_email_match",
        outcome,
        detail,
        user_id,
        provider = upstream.provider,
        subject = upstream.subject,
        "upstream sign-in matched an existing account by email"
    );
}

//! The session an upstream sign-in ends with.

use crate::AuthCtx;
use crate::session::SessionManager;
use crate::store::Session;

/// A session for `user_id`, minted only while the upstream identity still
/// maps to that account at the epoch read here. `Ok(None)` when a takeover
/// moved the account away during the sign-in.
pub(crate) async fn mint_for_upstream(
    ctx: &AuthCtx,
    user_id: &str,
    provider: &str,
    subject: &str,
) -> anyhow::Result<Option<Session>> {
    let Some(epoch) = ctx.users.auth_epoch(user_id).await? else {
        return Ok(None);
    };
    let linked = ctx.users.get_user_by_upstream(provider, subject).await?;
    if linked.is_none_or(|u| u.id != user_id) {
        return Ok(None);
    }
    SessionManager::with_default_duration(ctx.sessions.clone())
        .create_at_epoch(user_id, epoch)
        .await
        .map_err(anyhow::Error::from)
}

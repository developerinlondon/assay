//! The ways an account signs in: password, passkeys and linked upstream
//! identities. The account always keeps at least one.

#[cfg(all(feature = "auth-oidc-provider", feature = "auth-zanzibar"))]
pub mod routes;
pub(crate) mod schema_v31;
mod sql;

use serde::Serialize;

use crate::ctx::AuthCtx;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UpstreamLink {
    pub provider: String,
    pub subject: String,
    pub email: Option<String>,
    pub linked_at: Option<f64>,
}

#[async_trait::async_trait]
pub trait SignInStore: Send + Sync + 'static {
    async fn upstream_links(&self, user_id: &str) -> anyhow::Result<Vec<UpstreamLink>>;
    /// `false` when the identity is already linked, to this account or another.
    async fn link_upstream_once(&self, user_id: &str, link: &UpstreamLink) -> anyhow::Result<bool>;
    /// Record the email an already linked identity reported at sign-in.
    async fn note_upstream(&self, link: &UpstreamLink) -> anyhow::Result<()>;
    /// Rows removed.
    async fn unlink_upstream(&self, user_id: &str, provider: &str) -> anyhow::Result<u64>;
}

/// Every way `user_id` can sign in, counted: passkeys, a password and each
/// linked upstream identity.
pub(crate) async fn method_count(
    ctx: &AuthCtx,
    store: &dyn crate::console::store::ConsoleStore,
    user_id: &str,
) -> anyhow::Result<usize> {
    let passkeys = ctx.users.list_passkeys(user_id).await?.len();
    let password = usize::from(ctx.users.get_password_hash(user_id).await?.is_some());
    let links = match store.sign_in() {
        Some(s) => s.upstream_links(user_id).await?.len(),
        None => 0,
    };
    Ok(passkeys + password + links)
}

/// Removing `removing` of `total` methods leaves the account a way in.
pub(crate) fn leaves_a_way_in(total: usize, removing: usize) -> bool {
    total > removing
}

#[cfg(test)]
mod tests {
    use super::leaves_a_way_in;

    #[test]
    fn the_last_method_is_never_removed() {
        assert!(!leaves_a_way_in(1, 1));
        assert!(!leaves_a_way_in(2, 2));
        assert!(leaves_a_way_in(2, 1));
    }
}

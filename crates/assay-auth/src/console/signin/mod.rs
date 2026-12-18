//! The ways an account signs in: password, passkeys and linked upstream
//! identities. The account always keeps at least one.

#[cfg(all(feature = "auth-oidc-provider", feature = "auth-zanzibar"))]
pub mod routes;
pub(crate) mod schema_v31;
mod sql;

use serde::Serialize;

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
    /// Rows removed, or `None` when that would leave the account no way in.
    /// The account row stays locked from the count to the delete, so two
    /// removals cannot both pass it.
    async fn unlink_upstream_keeping_a_way_in(
        &self,
        _user_id: &str,
        _provider: &str,
    ) -> anyhow::Result<Option<u64>> {
        anyhow::bail!("this sign-in store cannot remove a method under the account lock")
    }
    /// As [`Self::unlink_upstream_keeping_a_way_in`], for one passkey.
    async fn delete_passkey_keeping_a_way_in(
        &self,
        _user_id: &str,
        _credential_id: &[u8],
    ) -> anyhow::Result<Option<u64>> {
        anyhow::bail!("this sign-in store cannot remove a method under the account lock")
    }
}

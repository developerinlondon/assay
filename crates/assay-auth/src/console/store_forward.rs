//! A `dyn ConsoleStore` reaches the Org and sign-in tables through its
//! accessors, so a store without them fails the call instead of the build.

use super::orgs::screens::{
    AgentJoin, JoinCode, OrgLink, OrgScreensStore, Redeemed, ServiceListing,
};
use super::orgs::{Org, OrgStore};
use super::signin::{SignInStore, UpstreamLink};
use super::store::ConsoleStore;
use super::tenancy_store::Invite;

macro_rules! forward {
    ($tr:ident, $acc:ident, $what:literal { $(fn $m:ident(&self $(, $a:ident: $t:ty)*) -> $r:ty;)* }) => {
        #[async_trait::async_trait]
        impl $tr for dyn ConsoleStore {
            $(async fn $m(&self $(, $a: $t)*) -> anyhow::Result<$r> {
                self.$acc()
                    .ok_or_else(|| anyhow::anyhow!(concat!("this console store has no ", $what)))?
                    .$m($($a),*)
                    .await
            })*
        }
    };
}

forward!(OrgStore, orgs, "Orgs" {
    fn get_org(&self, tenant_id: &str) -> Option<Org>;
    fn create_org(&self, org: &Org, owner: &str) -> ();
    fn rename_org(&self, tenant_id: &str, name: &str, now: f64) -> ();
    fn member_title(&self, tenant_id: &str, user_id: &str) -> Option<String>;
    fn set_member_title(&self, tenant_id: &str, user_id: &str, title: Option<&str>, now: f64) -> bool;
});

forward!(OrgScreensStore, org_screens, "Org screens" {
    fn inbound_policy(&self, tenant_id: &str) -> Option<String>;
    fn set_inbound_policy(&self, tenant_id: &str, policy: &str) -> bool;
    fn links_touching(&self, tenant_id: &str) -> Vec<OrgLink>;
    fn put_link(&self, link: &OrgLink) -> ();
    fn delete_link(&self, tenant_id: &str, peer_id: &str) -> u64;
    fn purge_org(&self, tenant_id: &str, now: f64) -> ();
    fn list_blocks(&self, tenant_id: &str) -> Vec<(String, f64)>;
    fn invite_by_hash(&self, code_hash: &str) -> Option<Invite>;
    fn create_join_code(&self, code: &JoinCode) -> ();
    fn list_join_codes(&self, tenant_id: &str) -> Vec<JoinCode>;
    fn revoke_join_code(&self, tenant_id: &str, id: &str, now: f64) -> bool;
    fn join_code_by_hash(&self, code_hash: &str) -> Option<JoinCode>;
    fn redeem_join_code(&self, code_hash: &str, join: AgentJoin, max_pending: i64, now: f64) -> Redeemed;
    fn list_joins(&self, tenant_id: &str) -> Vec<AgentJoin>;
    fn get_join(&self, id: &str) -> Option<AgentJoin>;
    fn decide_join(&self, tenant_id: &str, id: &str, status: &str, decided_by: &str, now: f64) -> bool;
    fn settle_join(&self, id: &str, agent: Option<(&str, &str)>) -> ();
    fn service_directory(&self) -> Vec<ServiceListing>;
    fn member_of_published(&self, user_id: &str) -> bool;
    fn set_member_of_published(&self, user_id: &str, on: bool, now: f64) -> ();
});

forward!(SignInStore, sign_in, "sign-in methods" {
    fn upstream_links(&self, user_id: &str) -> Vec<UpstreamLink>;
    fn link_upstream_once(&self, user_id: &str, link: &UpstreamLink) -> bool;
    fn note_upstream(&self, link: &UpstreamLink) -> ();
    fn unlink_upstream(&self, user_id: &str, provider: &str) -> u64;
    fn unlink_upstream_keeping_a_way_in(&self, user_id: &str, provider: &str) -> Option<u64>;
    fn delete_passkey_keeping_a_way_in(&self, user_id: &str, credential_id: &[u8]) -> Option<u64>;
});

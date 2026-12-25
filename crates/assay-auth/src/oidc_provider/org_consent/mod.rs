//! The `org` scope: at consent the signed-in user picks exactly one of
//! their own Orgs, and the client learns that Org alone. The choice is
//! re-checked against the user's memberships at every token mint.

mod flow;
mod page;
pub(crate) use page::option;
pub(crate) mod services;
pub(crate) mod store;

pub(crate) use flow::{approve, authorize};

use crate::console::orgs::OrgStore;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::console::orgs::org_did;
use crate::console::routes::tenant::orgs::fallback_name;
use crate::console::tenancy::{effective_role, lifecycle_block};
use crate::console::tenancy_store::TENANT_DELETED;
use crate::ctx::AuthCtx;

pub const ORG_SCOPE: &str = "org";

/// The consent form, with the Org picked when `org` was requested.
#[derive(Deserialize)]
pub struct ConsentForm {
    #[serde(flatten)]
    pub base: crate::oidc_provider::consent::ConsentSubmission,
    #[serde(default)]
    pub org: Option<String>,
}

/// The Org binding inside an access token.
#[derive(Deserialize)]
pub(crate) struct OrgClaim {
    #[serde(default)]
    pub org_id: Option<String>,
}

/// One Org the user belongs to, as shown at consent and put in claims.
#[derive(Clone, Debug, Serialize)]
pub struct OrgChoice {
    pub id: String,
    pub name: String,
    pub did: String,
    pub role: String,
}

pub(crate) fn wants_org(scopes: &[String]) -> bool {
    scopes.iter().any(|s| s == ORG_SCOPE)
}

/// `org` when `user` is a member of it and it is not deleted.
pub(crate) async fn membership(
    ctx: &AuthCtx,
    user: &str,
    org: &str,
) -> anyhow::Result<Option<OrgChoice>> {
    let store = ctx
        .console
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("console store not configured"))?;
    if !ctx.permits_org(org) {
        return Ok(None);
    }
    let Some(role) = effective_role(store.as_ref(), org, user).await? else {
        return Ok(None);
    };
    if lifecycle_block(store.as_ref(), org)
        .await?
        .is_some_and(|s| s == TENANT_DELETED)
    {
        return Ok(None);
    }
    let (name, did) = match store.get_org(org).await? {
        Some(o) => (o.name, o.did),
        None if ctx.users.get_user_by_id(org).await?.is_some() => {
            (fallback_name(ctx, org).await, org_did(org))
        }
        None => return Ok(None),
    };
    Ok(Some(OrgChoice {
        id: org.to_string(),
        name,
        did,
        role: role.as_str().to_string(),
    }))
}

/// Every Org the user may sign in as, subject to the deployment policy.
pub(crate) async fn user_orgs(ctx: &AuthCtx, user: &str) -> anyhow::Result<Vec<OrgChoice>> {
    let store = ctx
        .console
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("console store not configured"))?;
    let mut tenants = vec![user.to_string()];
    for m in store.memberships(user).await? {
        if !tenants.contains(&m.tenant_id) {
            tenants.push(m.tenant_id);
        }
    }
    let mut out = Vec::with_capacity(tenants.len());
    for t in tenants {
        if let Some(choice) = membership(ctx, user, &t).await? {
            out.push(choice);
        }
    }
    Ok(out)
}

/// Why an Org-bound token cannot be minted.
pub(crate) enum Unbound {
    Missing,
    NotMember,
    Lookup(anyhow::Error),
}

/// The Org a token for `scopes` is bound to: `None` when `org` was not
/// requested. Fails closed when it was requested and the binding is
/// absent or the user has since left the Org.
pub(crate) async fn bound_org(
    ctx: &AuthCtx,
    user: &str,
    scopes: &[String],
    org_id: Option<&str>,
) -> Result<Option<OrgChoice>, Unbound> {
    if !wants_org(scopes) {
        return Ok(None);
    }
    let org = org_id.ok_or(Unbound::Missing)?;
    match membership(ctx, user, org).await {
        Ok(Some(c)) => Ok(Some(c)),
        Ok(None) => Err(Unbound::NotMember),
        Err(e) => Err(Unbound::Lookup(e)),
    }
}

/// Add the bound Org's claims to a token or userinfo object.
pub(crate) fn add_claims(claims: &mut Value, org: &OrgChoice, actor_did: Option<&str>) {
    if let Some(obj) = claims.as_object_mut() {
        obj.insert("org_id".into(), Value::String(org.id.clone()));
        obj.insert("org".into(), Value::String(org.id.clone()));
        obj.insert("org_did".into(), Value::String(org.did.clone()));
        obj.insert("org_name".into(), Value::String(org.name.clone()));
        obj.insert("org_role".into(), Value::String(org.role.clone()));
        if let Some(did) = actor_did {
            obj.insert("actor_did".into(), Value::String(did.to_string()));
        }
    }
}

//! Who an agent acts for, as service-audience tokens state it. `act_for`
//! is the agent's enroller, only when the enroller also added the key that
//! signed the token exchange and owns the agent's tenant with an account
//! not being deleted; `tenant_owner` is an owner of the agent's tenant,
//! equal to `act_for` whenever `act_for` is set. Either is `None` when the
//! engine cannot vouch for it, so a service that requires both fails closed.

use crate::console::ConsoleStore;
use crate::console::account::{ACCOUNT_DELETED, ACCOUNT_PENDING, ACCOUNT_PURGING};
use crate::console::tenancy::{lifecycle_block, owners};
use crate::store::AgentInstance;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Accountable {
    pub act_for: Option<String>,
    pub tenant_owner: Option<String>,
}

/// `added_by` is the signing key's adder; a key anyone but the enroller
/// added acts for no one. Without a console store every tenant is its
/// founder's alone.
pub async fn accountable(
    console: Option<&dyn ConsoleStore>,
    instance: &AgentInstance,
    added_by: Option<&str>,
) -> anyhow::Result<Accountable> {
    let Some(store) = console else {
        return Ok(Accountable {
            act_for: instance
                .enrolled_by
                .clone()
                .filter(|user| *user == instance.tenant_id && added_by == Some(user.as_str())),
            tenant_owner: Some(instance.tenant_id.clone()),
        });
    };
    if lifecycle_block(store, &instance.tenant_id).await?.is_some() {
        return Ok(Accountable::default());
    }
    // `owners` leaves out accounts being purged or deleted.
    let mut owners = owners(store, &instance.tenant_id).await?;
    owners.sort();
    let enroller = instance
        .enrolled_by
        .clone()
        .filter(|user| owners.contains(user));
    let act_for = match &enroller {
        Some(user) if added_by == Some(user.as_str()) && status(store, user).await?.is_none() => {
            Some(user.clone())
        }
        _ => None,
    };
    let tenant_owner = enroller.or_else(|| owners.into_iter().next());
    Ok(Accountable {
        act_for,
        tenant_owner,
    })
}

/// `None` for a live account; otherwise its deletion status.
async fn status(store: &dyn ConsoleStore, user: &str) -> anyhow::Result<Option<String>> {
    Ok(store
        .account_state(user)
        .await?
        .map(|s| s.status)
        .filter(|s| {
            matches!(
                s.as_str(),
                ACCOUNT_PENDING | ACCOUNT_PURGING | ACCOUNT_DELETED
            )
        }))
}

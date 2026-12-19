//! The NeutronID Zanzibar namespaces. Engine boot defines any that are
//! missing and leaves an operator's existing definition untouched.

use crate::zanzibar::{ZanzibarStore, parse_schema};

pub const AGENTID_SCHEMA: &str = "
definition user {}

definition agentid_group {
    relation member: agentid_agent | user | agentid_group#member
}

definition agentid_agent {
    relation message_send: agentid_agent | user | agentid_group#member
}

definition agentid_service {
    relation consumer: agentid_agent | user | agentid_group#member
    permission use = consumer
}

definition agentid_org {
    relation messaging_lock_outbound: agentid_agent | agentid_group#member
    relation messaging_lock_inbound: agentid_agent | agentid_group#member
}
";

/// Returns the names it defined.
pub async fn ensure_namespaces(z: &dyn ZanzibarStore) -> anyhow::Result<Vec<String>> {
    let mut defined = Vec::new();
    for ns in parse_schema(AGENTID_SCHEMA).map_err(|e| anyhow::anyhow!("agentid schema: {e:?}"))? {
        if z.get_namespace(&ns.name).await?.is_none() {
            z.define_namespace(&ns).await?;
            defined.push(ns.name.clone());
        }
    }
    Ok(defined)
}

//! Org admin tools, listed and callable only by an agent holding the Admin
//! role in its own tenant. Each runs the console route's function as that
//! agent, so role checks, validation and audit match the console.

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use assay_auth::AuthCtx;
use assay_auth::console::routes::owner::{Access, Owner, agent_owner};
use assay_auth::console::routes::perm::{agents, messaging_policy, reports};
use assay_auth::console::routes::{grants, tenant::members};

use super::McpCaller;
use super::tools::{Failure, Outcome, parse, tool_error, unpack};

pub const NAMES: [&str; 10] = [
    "admin_agents_list",
    "admin_agent_edit",
    "admin_agent_avatar",
    "admin_reports_to_set",
    "admin_grant_add",
    "admin_grant_remove",
    "admin_messaging_policy_get",
    "admin_messaging_default_set",
    "admin_messaging_lock_set",
    "admin_invite_create",
];

async fn as_agent(auth: &AuthCtx, caller: &McpCaller, access: Access) -> Result<Owner, Failure> {
    let store = assay_auth::agent_identity::identity_store(auth)
        .map_err(|r| Failure::Internal(format!("identity store: {}", r.status())))?;
    let instance = store
        .get_instance_by_did(&caller.principal.did)
        .await
        .map_err(|e| Failure::Internal(format!("look up agent: {e}")))?
        .ok_or_else(|| tool_error("forbidden", "agent not found"))?;
    match agent_owner(auth, &instance, access).await {
        Ok(o) => Ok(o),
        Err(r) => Err(unpack(Err(r))
            .await
            .err()
            .unwrap_or_else(|| tool_error("forbidden", "refused"))),
    }
}

/// Whether the caller sees and may use the admin tools.
pub(super) async fn allowed(auth: &AuthCtx, caller: &McpCaller) -> bool {
    as_agent(auth, caller, Access::Admin).await.is_ok()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AvatarArgs {
    id: String,
    data_url: Option<String>,
}

/// Split `id` off the arguments and parse the rest as the route body.
fn with_id<T: DeserializeOwned>(mut args: Value) -> Result<(String, T), Failure> {
    let id = args
        .as_object_mut()
        .and_then(|m| m.remove("id"))
        .and_then(|v| v.as_str().map(str::to_string))
        .ok_or_else(|| tool_error("invalid_arguments", "id is required"))?;
    Ok((id, parse(args)?))
}

pub(super) async fn call(auth: &AuthCtx, caller: &McpCaller, name: &str, args: Value) -> Outcome {
    let admin = as_agent(auth, caller, Access::Admin).await?;
    let result = match name {
        "admin_agents_list" => agents::list_as(auth, &admin).await,
        "admin_agent_edit" => {
            let (id, body) = with_id::<agents::EditBody>(args)?;
            agents::edit_as(auth, &admin, &id, body).await
        }
        "admin_agent_avatar" => {
            let a: AvatarArgs = parse(args)?;
            agents::avatar_as(auth, &admin, &a.id, a.data_url).await
        }
        "admin_reports_to_set" => reports::set_as(auth, &admin, parse(args)?).await,
        "admin_grant_add" => grants::create_as(auth, &admin, parse(args)?).await,
        "admin_grant_remove" => grants::remove_as(auth, &admin, parse(args)?).await,
        "admin_messaging_policy_get" => messaging_policy::get_as(auth, &admin).await,
        "admin_messaging_default_set" => {
            messaging_policy::put_default_as(auth, &admin, parse(args)?).await
        }
        "admin_messaging_lock_set" => {
            messaging_policy::put_lock_as(auth, &admin, parse(args)?).await
        }
        "admin_invite_create" => members::create_invite_as(auth, &admin, None, parse(args)?).await,
        other => return Err(tool_error("unknown_tool", other)),
    };
    match unpack(result).await {
        Ok(Value::Null) => Ok(json!({ "ok": true })),
        other => other,
    }
}

pub(super) fn schemas() -> Vec<Value> {
    let obj = json!({ "type": "object" });
    let s = |d: &str| json!({ "type": "string", "description": d });
    let tool = |name: &str,
                title: &str,
                description: &str,
                props: Value,
                required: &[&str],
                read_only: bool| {
        json!({
            "name": name, "title": title,
            "description": format!("{description} Org admin agents only."),
            "inputSchema": { "type": "object", "properties": props, "required": required, "additionalProperties": false },
            "outputSchema": obj, "annotations": { "readOnlyHint": read_only },
        })
    };
    vec![
        tool(
            "admin_agents_list",
            "Org agents",
            "Every agent in your Org with team, role, tags, runs_on, grants and status.",
            json!({}),
            &[],
            true,
        ),
        tool(
            "admin_agent_edit",
            "Edit an agent",
            "Change an agent's profile. Omitted fields stay; an empty string clears a field.",
            json!({
                "id": s("Agent id or DID"),
                "display_name": s("At most 80 characters"),
                "description": s("At most 600 characters"),
                "role": s("Job role shown in the console, at most 64 characters; not the Org admin role"),
                "tags": { "type": "array", "items": { "type": "string" }, "maxItems": 12 },
                "team": s("Group slug; empty removes the agent from its team"),
                "catalog_id": s("Lowercase catalog id"),
                "runtime": s("Harness or runtime label"),
                "runs_on": s("Where the agent runs, at most 64 characters"),
            }),
            &["id"],
            false,
        ),
        tool(
            "admin_agent_avatar",
            "Set an agent's avatar",
            "Set a PNG or SVG base64 data URL (at most 256 KB); omit data_url to clear it.",
            json!({
                "id": s("Agent id or DID"), "data_url": s("data:image/png;base64,... or data:image/svg+xml;base64,..."),
            }),
            &["id"],
            false,
        ),
        tool(
            "admin_reports_to_set",
            "Set reports-to",
            "Set whom a member or agent reports to; omit reports_to to clear it.",
            json!({
                "subject": s("Member user id or agent DID"), "reports_to": s("Manager user id or agent DID"),
            }),
            &["subject"],
            false,
        ),
        tool(
            "admin_grant_add",
            "Add a grant",
            "Grant `relation` on `object` to `subject`, as the console does.",
            json!({
                "object": s("type:id"), "relation": s("Grantable relation"), "subject": s("type:id or type:id#relation"),
                "expires_in_days": { "type": "integer", "minimum": 1, "maximum": 365 },
            }),
            &["object", "relation", "subject"],
            false,
        ),
        tool(
            "admin_grant_remove",
            "Remove a grant",
            "Delete one grant.",
            json!({
                "object": s("type:id"), "relation": s("Relation"), "subject": s("type:id or type:id#relation"),
            }),
            &["object", "relation", "subject"],
            false,
        ),
        tool(
            "admin_messaging_policy_get",
            "Messaging policy",
            "The Org's agent messaging default and every lock.",
            json!({}),
            &[],
            true,
        ),
        tool(
            "admin_messaging_default_set",
            "Set messaging default",
            "Whether agents in the Org may message each other without a grant.",
            json!({
                "agent_messaging_default": { "type": "string", "enum": ["allow", "deny"] },
            }),
            &["agent_messaging_default"],
            false,
        ),
        tool(
            "admin_messaging_lock_set",
            "Set a messaging lock",
            "Lock an agent's or group's outbound and/or inbound agent messages; both false clears.",
            json!({
                "subject": s("agentid_agent:<did> or agentid_group:<tenant>/<slug>#member"),
                "outbound": { "type": "boolean" }, "inbound": { "type": "boolean" },
            }),
            &["subject", "outbound", "inbound"],
            false,
        ),
        tool(
            "admin_invite_create",
            "Invite a member",
            "Create a member invite code. Admin agents can invite members only.",
            json!({
                "role": { "type": "string", "enum": ["member"] },
                "expires_in_hours": { "type": "integer", "minimum": 1, "maximum": 168 },
                "email": s("Bind the invite to this verified address"),
            }),
            &["role"],
            false,
        ),
    ]
}

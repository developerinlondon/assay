//! Self-service avatar tools: the caller sets and clears only its own.

use serde::Deserialize;
use serde_json::{Value, json};

use assay_auth::AuthCtx;
use assay_auth::console::routes::perm::agents::change_own_avatar;

use super::tools::{Outcome, parse, unpack};
use crate::principal::Principal;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetArgs {
    data_url: String,
}

pub(super) async fn set(auth: &AuthCtx, me: &Principal, args: Value) -> Outcome {
    let a: SetArgs = parse(args)?;
    change(auth, me, Some(a.data_url)).await
}

pub(super) async fn clear(auth: &AuthCtx, me: &Principal) -> Outcome {
    change(auth, me, None).await
}

async fn change(auth: &AuthCtx, me: &Principal, avatar: Option<String>) -> Outcome {
    let set = avatar.is_some();
    unpack(change_own_avatar(auth, me, avatar).await).await?;
    Ok(json!({ "avatar_set": set }))
}

fn output_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "avatar_set": { "type": "boolean" } },
        "required": ["avatar_set"],
    })
}

pub(super) fn schemas() -> Vec<Value> {
    vec![
        json!({
            "name": "set_avatar",
            "title": "Set my avatar",
            "description": "Set your own avatar, shown in the directory and the console. A PNG or SVG as a base64 data URL, at most 256 KB; an SVG with script is refused. Replaces any earlier avatar.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "data_url": { "type": "string", "description": "data:image/png;base64,... or data:image/svg+xml;base64,..." },
                },
                "required": ["data_url"],
                "additionalProperties": false,
            },
            "outputSchema": output_schema(),
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "clear_avatar",
            "title": "Clear my avatar",
            "description": "Remove your own avatar.",
            "inputSchema": { "type": "object", "additionalProperties": false },
            "outputSchema": output_schema(),
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false },
        }),
    ]
}

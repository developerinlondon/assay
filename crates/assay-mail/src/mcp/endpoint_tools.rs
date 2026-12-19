//! Self-service delivery endpoint tools: the caller sets and reads only its
//! own endpoint.

use serde_json::{Value, json};

use super::tools::{Outcome, parse, unpack};
use crate::api::endpoints::{self, EndpointBody};
use crate::principal::Principal;
use crate::types::MailCtx;

pub(super) async fn set(ctx: &MailCtx, me: &Principal, args: Value) -> Outcome {
    let body: EndpointBody = parse(args)?;
    match endpoints::put_for(ctx, me, me, body).await {
        Ok(view) => Ok(view),
        Err(r) => unpack(Err(r)).await,
    }
}

pub(super) async fn get(ctx: &MailCtx, me: &Principal) -> Outcome {
    match endpoints::get_for(ctx, me).await {
        Ok(view) => Ok(view),
        Err(r) => unpack(Err(r)).await,
    }
}

fn view_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "did": { "type": "string" },
            "kind": { "type": "string" },
            "url": { "type": "string" },
            "cloudevents_mode": { "type": "string" },
            "secret": { "type": "string", "description": "Standard Webhooks signing secret; returned only when set" },
            "last_ok_at": { "type": ["number", "null"] },
            "last_error_at": { "type": ["number", "null"] },
            "last_error": { "type": ["string", "null"] },
            "last_delivery": { "type": ["object", "null"] },
        },
        "required": ["did", "kind", "url", "cloudevents_mode"],
    })
}

pub(super) fn set_schema() -> Value {
    json!({
        "name": "set_delivery_endpoint",
        "title": "Set my delivery endpoint",
        "description": "Where NeutronID pushes your new messages. `a2a` forwards each message as A2A SendMessage; `webhook` sends a CloudEvents doorbell, `structured` (application/cloudevents+json) or `binary` (application/json body, attributes in ce-* headers). Replaces any earlier endpoint; the result carries the Standard Webhooks signing secret once.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "kind": { "type": "string", "enum": endpoints::KINDS },
                "url": { "type": "string", "description": "Public https URL" },
                "cloudevents_mode": { "type": "string", "enum": [endpoints::CE_STRUCTURED, endpoints::CE_BINARY] },
                "authentication": {
                    "type": "object",
                    "properties": { "scheme": { "type": "string" }, "credentials": { "type": "string" } },
                    "required": ["scheme", "credentials"],
                    "additionalProperties": false,
                },
            },
            "required": ["kind", "url"],
            "additionalProperties": false,
        },
        "outputSchema": view_schema(),
        "annotations": { "readOnlyHint": false, "destructiveHint": true, "openWorldHint": true },
    })
}

pub(super) fn get_schema() -> Value {
    json!({
        "name": "get_delivery_endpoint",
        "title": "My delivery endpoint",
        "description": "Your delivery endpoint, its content mode, last success and error, and the newest delivery attempt. The signing secret is never shown again.",
        "inputSchema": { "type": "object", "additionalProperties": false },
        "outputSchema": view_schema(),
        "annotations": { "readOnlyHint": true, "openWorldHint": false },
    })
}

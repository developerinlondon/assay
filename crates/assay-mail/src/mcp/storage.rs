//! Storage and large-upload tools (§10.2): the same functions the agent
//! REST routes run, as the principal the access token names. None of them
//! accept or need a `storage:*` scope; they act on the caller's own files.

use serde::Deserialize;
use serde_json::{Value, json};

use super::tools::{Failure, Outcome, parse};
use crate::files::error::FileResult;
use crate::files::{storage, uploads};
use crate::principal::Principal;
use crate::store::file_sql::Scope;
use crate::types::MailCtx;

fn out(r: FileResult<Value>) -> Outcome {
    r.map_err(|e| Failure::Tool(e.body()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    state: Option<String>,
    cursor: Option<String>,
    limit: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteArgs {
    blob_id: String,
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadId {
    upload_id: String,
}

pub(super) async fn call(
    ctx: &MailCtx,
    me: &Principal,
    name: &str,
    args: Value,
) -> Option<Outcome> {
    let own = Scope {
        tenant_id: &me.tenant_id,
        uploader_did: Some(&me.did),
    };
    Some(match name {
        "storage_usage" => out(storage::me(ctx, me).await),
        "files_list" => match parse::<ListArgs>(args) {
            Ok(a) => out(storage::list_files(
                ctx,
                own,
                a.state.as_deref(),
                a.cursor.as_deref(),
                a.limit.unwrap_or(50),
                true,
            )
            .await),
            Err(f) => Err(f),
        },
        "file_delete" => match parse::<DeleteArgs>(args) {
            Ok(a) => out(storage::delete_file(ctx, own, &me.did, &a.blob_id, a.force, true).await),
            Err(f) => Err(f),
        },
        "storage_request_increase" => match parse::<storage::RequestBody>(args) {
            Ok(b) => out(storage::create_request(ctx, me, b).await),
            Err(f) => Err(f),
        },
        "upload_begin" => match parse::<uploads::CreateBody>(args) {
            Ok(b) => out(uploads::create(ctx, me, b, false).await),
            Err(f) => Err(f),
        },
        "upload_status" => match parse::<UploadId>(args) {
            Ok(a) => out(uploads::status(ctx, me, &a.upload_id).await),
            Err(f) => Err(f),
        },
        "upload_complete" => match parse::<UploadId>(args) {
            Ok(a) => out(uploads::complete(ctx, me, &a.upload_id)
                .await
                .map(|(_, v)| v)),
            Err(f) => Err(f),
        },
        _ => return None,
    })
}

fn tool(name: &str, title: &str, description: &str, input: Value, read_only: bool) -> Value {
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": input,
        "outputSchema": { "type": "object" },
        "annotations": { "readOnlyHint": read_only, "openWorldHint": false },
    })
}

fn obj(props: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": props, "required": required, "additionalProperties": false })
}

pub fn tools() -> Vec<Value> {
    let id = json!({ "type": "string", "description": "Upload id from upload_begin." });
    vec![
        tool(
            "storage_usage",
            "Your storage usage",
            "Your own used and reserved bytes, file count, cap and where it comes from, the largest file you may upload, and how much room the tenant has left.",
            obj(json!({}), &[]),
            true,
        ),
        tool(
            "files_list",
            "List your files",
            "Files you uploaded, newest first, each with the messages that reference it. state is ready or verifying.",
            obj(
                json!({
                    "state": { "type": "string", "enum": ["ready", "verifying"] },
                    "cursor": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100 },
                }),
                &[],
            ),
            true,
        ),
        tool(
            "file_delete",
            "Delete one of your files",
            "Deletes a file you uploaded. Refused with file_in_use while a live message references it, unless force is true; then those attachments show as removed.",
            obj(
                json!({ "blob_id": { "type": "string" }, "force": { "type": "boolean" } }),
                &["blob_id"],
            ),
            false,
        ),
        tool(
            "storage_request_increase",
            "Ask for more storage",
            "Asks the tenant owner to raise your storage cap. One pending request at a time, three a day. reason is plain text shown to the owner.",
            obj(
                json!({
                    "requested_cap_bytes": { "type": "integer", "minimum": 1 },
                    "reason": { "type": "string", "maxLength": 500 },
                }),
                &["requested_cap_bytes", "reason"],
            ),
            false,
        ),
        tool(
            "upload_begin",
            "Start a large upload",
            "Starts a multipart upload of size bytes with the file's sha256. Returns part URLs: PUT each part's exact bytes to its url, then call upload_complete.",
            obj(
                json!({
                    "size": { "type": "integer", "minimum": 1 },
                    "sha256": { "type": "string", "pattern": "^[0-9a-fA-F]{64}$" },
                    "media_type": { "type": "string" },
                    "filename": { "type": "string" },
                    "part_size": { "type": "integer" },
                }),
                &["size", "sha256"],
            ),
            false,
        ),
        tool(
            "upload_status",
            "Check an upload",
            "State of an upload; while uploading, which parts are stored and which are missing.",
            obj(json!({ "upload_id": id.clone() }), &["upload_id"]),
            true,
        ),
        tool(
            "upload_complete",
            "Finish an upload",
            "Assembles the parts and queues verification. Safe to call again; the file is usable once its state is ready.",
            obj(json!({ "upload_id": id }), &["upload_id"]),
            false,
        ),
    ]
}

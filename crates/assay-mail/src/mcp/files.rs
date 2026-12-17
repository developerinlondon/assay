//! `upload_file` and `download_file`: blobs over MCP, base64 in both
//! directions, bounded by the tool response cap.

use data_encoding::BASE64;
use serde::Deserialize;
use serde_json::{Value, json};

use super::tools::{Failure, MAX_RESPONSE_BYTES, Outcome, parse, tool_error};
use crate::blobs;
use crate::principal::Principal;
use crate::types::MailCtx;

/// Base64 grows bytes by 4/3; keep the encoded file under the response cap.
const MAX_INLINE_DOWNLOAD: usize = MAX_RESPONSE_BYTES / 4 * 3 - 4096;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UploadArgs {
    content_base64: String,
    filename: Option<String>,
    media_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DownloadArgs {
    blob_id: String,
}

fn internal(e: anyhow::Error) -> Failure {
    tracing::error!(error = %e, "messages mcp: blob store");
    Failure::Internal("blob store".into())
}

pub(super) async fn upload(ctx: &MailCtx, me: &Principal, args: Value) -> Outcome {
    let a: UploadArgs = parse(args)?;
    let bytes = BASE64
        .decode(a.content_base64.as_bytes())
        .map_err(|_| tool_error("invalid_arguments", "content_base64 is not base64"))?;
    match blobs::store(ctx, me, &bytes, a.media_type.as_deref(), a.filename)
        .await
        .map_err(internal)?
    {
        blobs::Stored::Created(b) | blobs::Stored::Existing(b) => Ok(blobs::view(ctx, &b)),
        blobs::Stored::OverQuota => Err(tool_error(
            "quota_exceeded",
            "the tenant's file quota is full",
        )),
        blobs::Stored::TooLarge => Err(tool_error(
            "file_too_large",
            "file exceeds the server's limit",
        )),
    }
}

pub(super) async fn download(ctx: &MailCtx, me: &Principal, args: Value) -> Outcome {
    let a: DownloadArgs = parse(args)?;
    let blob = blobs::readable(ctx, me, &a.blob_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| tool_error("not_found", "file not found"))?;
    let mut out = blobs::view(ctx, &blob);
    match &blob.content {
        Some(bytes) if bytes.len() <= MAX_INLINE_DOWNLOAD => {
            out["content_base64"] = json!(BASE64.encode(bytes));
        }
        _ => out["too_large_inline"] = json!(true),
    }
    out["trust"] = json!("untrusted_data");
    Ok(out)
}

//! The verify queue worker (§5.3): one streamed read per job into SHA-256
//! and a magic-byte sniffer, resuming with `Range` on a transient error.
//! Only a complete read whose digest differs is a mismatch.

use std::time::Duration;

use futures_util::StreamExt;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::audit;
use super::content::sniff;
use super::object_store::ObjectStore;
use crate::ids::now_secs;
use crate::store::files_sql::{Claimed, Settle};
use crate::types::MailCtx;

const LEASE_SECS: f64 = 600.0;
const RENEW_EVERY_SECS: f64 = 60.0;
const RESUMES_PER_PASS: u32 = 5;
const SNIFF_BYTES: usize = 512;

pub enum Pass {
    Digest(String, Option<&'static str>),
    Transient(String),
}

/// Stream the object once into the hasher; a dropped stream resumes from
/// the last byte read, since the hasher state is still in memory.
pub async fn hash_object(ctx: &MailCtx, store: &dyn ObjectStore, claimed: &Claimed) -> Pass {
    let u = &claimed.upload;
    let mut hasher = Sha256::new();
    let mut head: Vec<u8> = Vec::with_capacity(SNIFF_BYTES);
    let mut offset: u64 = 0;
    let mut resumes = 0;
    let mut renewed = now_secs();
    loop {
        let mut stream = match store.get_stream(&u.object_key, offset).await {
            Ok(s) => s,
            Err(e) if e.is_transient() && resumes < RESUMES_PER_PASS => {
                resumes += 1;
                continue;
            }
            Err(e) => return Pass::Transient(e.code),
        };
        let mut broke = None;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    if head.len() < SNIFF_BYTES {
                        let take = (SNIFF_BYTES - head.len()).min(bytes.len());
                        head.extend_from_slice(&bytes[..take]);
                    }
                    hasher.update(&bytes);
                    offset += bytes.len() as u64;
                    if now_secs() - renewed > RENEW_EVERY_SECS {
                        renewed = now_secs();
                        let _ = ctx
                            .store
                            .renew_lease(&u.id, &ctx.files.worker_id, renewed + LEASE_SECS)
                            .await;
                    }
                }
                Err(e) => {
                    broke = Some(e);
                    break;
                }
            }
        }
        match broke {
            None if offset != u.size_bytes as u64 => {
                // A short or overlong read is the store's fault, not the
                // uploader's: never a mismatch.
                return Pass::Transient(format!("read_{offset}_of_{}", u.size_bytes));
            }
            None => {
                let digest = data_encoding::HEXLOWER.encode(&hasher.finalize());
                return Pass::Digest(digest, sniff(&head));
            }
            Some(e) if resumes < RESUMES_PER_PASS => {
                resumes += 1;
                tracing::debug!(code = %e.code, offset, "files verify: resuming read");
            }
            Some(e) => return Pass::Transient(e.code),
        }
    }
}

fn backoff(attempts: i64) -> f64 {
    (30.0 * 2f64.powi(attempts.clamp(0, 8) as i32)).min(3600.0)
}

/// Claim and process one job; `false` when nothing was due.
pub async fn run_once(ctx: &MailCtx) -> anyhow::Result<bool> {
    let Some(store) = ctx.files.s3().cloned() else {
        return Ok(false);
    };
    let cfg = &ctx.files.cfg;
    let Some(claimed) = ctx
        .store
        .claim_verify(
            &ctx.files.worker_id,
            now_secs(),
            LEASE_SECS,
            cfg.verify_per_tenant_concurrency,
        )
        .await?
    else {
        return Ok(false);
    };
    let u = &claimed.upload;
    match hash_object(ctx, store.as_ref(), &claimed).await {
        Pass::Digest(digest, detected) if digest == u.sha256 => {
            let settled = ctx.store.to_ready(&u.id, detected, now_secs()).await?;
            if settled == Settle::Fenced {
                super::uploads::fenced(ctx, u).await;
            }
            if settled == Settle::Moved {
                audit::record(
                    ctx,
                    &u.tenant_id,
                    &u.uploader_did,
                    "files.verified",
                    json!({ "blob_id": u.id, "size": u.size_bytes, "detected_type": detected }),
                )
                .await;
                super::notify::after_change(ctx, &u.tenant_id, &u.uploader_did).await;
            }
        }
        Pass::Digest(_, _) => {
            if ctx
                .store
                .fail_upload(&u.id, "digest_mismatch", now_secs())
                .await?
            {
                ctx.files
                    .metrics
                    .verify_failures_total
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                audit::record(
                    ctx,
                    &u.tenant_id,
                    &u.uploader_did,
                    "files.verify_failed",
                    json!({ "blob_id": u.id }),
                )
                .await;
            }
        }
        Pass::Transient(code) => {
            let stalled = claimed.attempts >= cfg.verify_max_attempts;
            ctx.store
                .verify_retry(
                    &u.id,
                    now_secs() + backoff(claimed.attempts),
                    &code,
                    stalled,
                )
                .await?;
            if stalled {
                tracing::error!(upload = %u.id, code = %code, "files_verify_stuck: verify gave up after transient failures");
                ctx.files.metrics.verify_stuck.store(
                    ctx.store.stalled_verifies().await?,
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
        }
    }
    Ok(true)
}

/// `verify_concurrency` workers polling the queue.
pub fn spawn_verify(ctx: &MailCtx) -> Vec<tokio::task::JoinHandle<()>> {
    if ctx.files.s3().is_none() {
        return Vec::new();
    }
    (0..ctx.files.cfg.verify_concurrency.max(1))
        .map(|_| {
            let ctx = ctx.clone();
            assay_domain::supervise::spawn_supervised("files-verify", move || {
                let ctx = ctx.clone();
                async move {
                    loop {
                        match run_once(&ctx).await {
                            Ok(true) => {}
                            Ok(false) => tokio::time::sleep(Duration::from_secs(2)).await,
                            Err(e) => {
                                tracing::warn!(error = %e, "files verify: worker error");
                                tokio::time::sleep(Duration::from_secs(5)).await;
                            }
                        }
                    }
                }
            })
        })
        .collect()
}

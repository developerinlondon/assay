//! The s3-backend test lab over the in-memory store, shared by the
//! large-file test binaries.

use std::sync::Arc;

use assay_mail::files::memory::MemoryStore;
use assay_mail::files::{Backend, FilesConfig, FilesCtx, MIB, verify};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Who, World};

pub struct Lab {
    pub world: World,
    pub store: Arc<MemoryStore>,
    pub phone: String,
    pub phone_tok: String,
    pub batch: String,
    pub batch_tok: String,
}

pub fn cfg() -> FilesConfig {
    FilesConfig {
        backend: Backend::S3,
        deployment_prefix: "agid-test".into(),
        default_quota_bytes: 100 * MIB,
        default_max_file_bytes: 50 * MIB,
        ..FilesConfig::default()
    }
}

pub async fn lab_with(cfg: FilesConfig) -> Lab {
    let store = Arc::new(MemoryStore::default());
    let files = FilesCtx::new_unwrapped(cfg, Some(store.clone()));
    files.set_conformant(true);
    let world = World::with_files(files).await;
    let phone = world.add_agent("usr_a", "paul00000001", "Phone").await;
    let batch = world.add_agent("usr_a", "ada000000002", "Batch").await;
    Lab {
        phone_tok: phone.clone(),
        batch_tok: batch.clone(),
        world,
        store,
        phone,
        batch,
    }
}

pub fn sha(bytes: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(&Sha256::digest(bytes))
}

pub fn file(size: usize) -> Vec<u8> {
    (0..size).map(|i| (i * 31 % 251) as u8).collect()
}

impl Lab {
    pub async fn begin(&self, tok: &str, body: &[u8], declared_sha: &str) -> super::Reply {
        self.world
            .call(
                Who::Token(tok),
                "POST",
                "/uploads",
                Some(json!({
                    "size": body.len(), "sha256": declared_sha,
                    "media_type": "video/mp4", "filename": "IMG 1.MOV", "part_size": 5 * MIB,
                })),
            )
            .await
    }

    pub fn put_parts(&self, created: &Value, body: &[u8]) {
        let part = created["part_size"].as_u64().unwrap() as usize;
        for p in created["parts"].as_array().unwrap() {
            let n = p["n"].as_u64().unwrap() as usize;
            let chunk = &body[(n - 1) * part..(n * part).min(body.len())];
            self.store
                .put_url(p["url"].as_str().unwrap(), chunk)
                .expect("part put");
        }
    }

    /// Begin, put every part, complete, verify: the blob id.
    pub async fn upload(&self, tok: &str, body: &[u8]) -> String {
        let r = self.begin(tok, body, &sha(body)).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
        self.put_parts(&r.body, body);
        let id = r.body["upload_id"].as_str().unwrap().to_string();
        let c = self.complete(tok, &id).await;
        assert_eq!(c.status, StatusCode::ACCEPTED, "{}", c.body);
        while verify::run_once(&self.world.mail).await.unwrap() {}
        id
    }

    pub async fn complete(&self, tok: &str, id: &str) -> super::Reply {
        self.world
            .call(
                Who::Token(tok),
                "POST",
                &format!("/uploads/{id}/complete"),
                None,
            )
            .await
    }

    pub async fn usage(&self, did: &str) -> (i64, i64) {
        let a = self
            .world
            .mail
            .store
            .agent_usage("usr_a", did)
            .await
            .unwrap();
        (a.usage.used(), a.usage.reserved_bytes)
    }
}

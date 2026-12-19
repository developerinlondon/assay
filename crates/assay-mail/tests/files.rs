//! Files: upload, reference, download, and who may fetch what.

mod common;

use assay_mail::MailLimits;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{Who, World};
use serde_json::{Value, json};
use tower::ServiceExt;

struct Lab {
    world: World,
    paul: String,
    ada: String,
    eve: String,
}

async fn lab_with(limits: MailLimits) -> Lab {
    let world = World::with_limits(limits).await;
    let paul = world.add_agent("usr_a", "paul00000001", "Paul").await;
    let ada = world.add_agent("usr_a", "ada000000002", "Ada").await;
    let eve = world.add_agent("usr_a", "eve000000003", "Eve").await;
    world.allow(&ada, World::agent_subject(&paul)).await;
    world.allow(&ada, World::agent_subject(&eve)).await;
    Lab {
        world,
        paul,
        ada,
        eve,
    }
}

async fn lab() -> Lab {
    lab_with(MailLimits::default()).await
}

struct Raw {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

impl Lab {
    async fn raw(
        &self,
        did: &str,
        method: &str,
        uri: &str,
        ct: &str,
        extra: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Raw {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {}", self.world.token(did)))
            .header("content-type", ct);
        for (k, v) in extra {
            req = req.header(*k, *v);
        }
        let resp = self
            .world
            .app
            .clone()
            .oneshot(req.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = axum::body::to_bytes(resp.into_body(), 64 << 20)
            .await
            .unwrap()
            .to_vec();
        Raw {
            status,
            headers,
            body,
        }
    }

    async fn upload(&self, did: &str, bytes: &[u8], ct: &str, extra: &[(&str, &str)]) -> Raw {
        self.raw(
            did,
            "POST",
            "/api/v1/engine/messages/blobs?filename=page.html",
            ct,
            extra,
            bytes.to_vec(),
        )
        .await
    }

    async fn download(&self, did: &str, id: &str) -> Raw {
        let uri = format!("/api/v1/engine/messages/blobs/{id}");
        self.raw(did, "GET", &uri, "application/json", &[], Vec::new())
            .await
    }
}

fn json_of(raw: &Raw) -> Value {
    serde_json::from_slice(&raw.body).unwrap()
}

#[tokio::test]
async fn an_uploaded_file_reaches_the_recipient_intact_and_inert() {
    let l = lab().await;
    let html = b"<script>alert(1)</script>";
    let up = l.upload(&l.paul, html, "text/html", &[]).await;
    assert_eq!(up.status, StatusCode::CREATED);
    let blob = json_of(&up);
    assert_eq!(blob["sha256"], assay_mail::parts::hex_sha256(html));
    let again = l.upload(&l.paul, html, "text/html", &[]).await;
    assert_eq!(
        again.status,
        StatusCode::OK,
        "same bytes from the same uploader dedupe"
    );
    assert_eq!(json_of(&again)["blob_id"], blob["blob_id"]);

    let id = blob["blob_id"].as_str().unwrap();
    assert_eq!(
        l.download(&l.ada, id).await.status,
        StatusCode::NOT_FOUND,
        "not shared yet"
    );
    let sent = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({ "to_did": l.ada, "parts": [{ "text": "see file" }, { "url": blob["url"] }] }),
        )
        .await;
    assert_eq!(sent.status, StatusCode::CREATED, "{:?}", sent.body);

    let got = l.download(&l.ada, id).await;
    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(got.body, html);
    let h = |k: &str| got.headers.get(k).unwrap().to_str().unwrap().to_string();
    assert_eq!(h("x-content-type-options"), "nosniff");
    assert_eq!(h("content-security-policy"), "sandbox");
    assert!(h("content-disposition").starts_with("attachment"));
    assert!(h("repr-digest").starts_with("sha-256=:"));

    let read = l
        .world
        .call(
            Who::Token(&l.ada),
            "GET",
            &format!("/messages/{}", sent.body["id"].as_str().unwrap()),
            None,
        )
        .await;
    let part = &read.body["parts"][1];
    assert_eq!(part["metadata"]["neutronid.ai/sha256"], blob["sha256"]);
    assert_eq!(part["metadata"]["neutronid.ai/size"], html.len());
    assert_eq!(
        l.download(&l.eve, id).await.status,
        StatusCode::NOT_FOUND,
        "a bystander sees nothing"
    );
}

#[tokio::test]
async fn nobody_forwards_a_blob_they_did_not_upload() {
    let l = lab().await;
    let up = json_of(&l.upload(&l.paul, b"mine", "text/plain", &[]).await);
    let r = l
        .world
        .send(
            Who::Token(&l.eve),
            json!({ "to_did": l.ada, "parts": [{ "url": up["url"] }] }),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn upload_limits_digest_and_quota_are_enforced() {
    let limits = MailLimits {
        max_file_bytes: 8,
        tenant_blob_quota_bytes: 12,
        ..MailLimits::default()
    };
    let l = lab_with(limits).await;
    let wrong = l
        .upload(&l.paul, b"abc", "text/plain", &[("x-content-sha256", "00")])
        .await;
    assert_eq!(wrong.status, StatusCode::UNPROCESSABLE_ENTITY);
    let big = l.upload(&l.paul, b"123456789", "text/plain", &[]).await;
    assert_eq!(big.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        l.upload(&l.paul, b"12345678", "text/plain", &[])
            .await
            .status,
        StatusCode::CREATED
    );
    let over = l.upload(&l.eve, b"abcdefgh", "text/plain", &[]).await;
    assert_eq!(
        over.status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "the quota is per tenant"
    );
    assert_eq!(json_of(&over)["error"], "quota_exceeded");
}

#[tokio::test]
async fn guessed_ids_and_purged_messages_leave_nothing_to_fetch() {
    let l = lab().await;
    assert_eq!(
        l.download(&l.ada, "01J00000000000000000000000")
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        l.download(&l.ada, "../etc/passwd").await.status,
        StatusCode::NOT_FOUND
    );
    let up = json_of(&l.upload(&l.paul, b"short-lived", "text/plain", &[]).await);
    l.world
        .send(
            Who::Token(&l.paul),
            json!({ "to_did": l.ada, "parts": [{ "url": up["url"] }], "ttl_secs": 60 }),
        )
        .await;
    let id = up["blob_id"].as_str().unwrap();
    assert_eq!(l.download(&l.ada, id).await.status, StatusCode::OK);
    sqlx::query("UPDATE mail.messages SET expires_at = 1.0")
        .execute(&l.world.pool)
        .await
        .unwrap();
    assert_eq!(l.download(&l.ada, id).await.status, StatusCode::NOT_FOUND);
    sqlx::query("UPDATE mail.blobs SET expires_at = 1.0")
        .execute(&l.world.pool)
        .await
        .unwrap();
    l.world
        .mail
        .store
        .purge(assay_mail::ids::now_secs(), 0, 86_400)
        .await
        .unwrap();
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mail.blobs")
        .fetch_one(&l.world.pool)
        .await
        .unwrap();
    assert_eq!(left, 0, "the blob goes with its last message");
}

#[tokio::test]
async fn files_travel_over_mcp_too() {
    let world = World::with_mcp(MailLimits::default()).await;
    world.add_owner("usr_a", "nayeem").await;
    let agent = world.connect_mcp_agent("usr_a", "Claude").await;
    let up = world
        .tool(
            &agent.token,
            "upload_file",
            json!({ "content_base64": "aGVsbG8=", "filename": "h.txt", "media_type": "text/plain" }),
        )
        .await;
    let blob = &up["structuredContent"];
    assert_eq!(blob["size"], 5);
    let down = world
        .tool(
            &agent.token,
            "download_file",
            json!({ "blob_id": blob["blob_id"] }),
        )
        .await;
    assert_eq!(down["structuredContent"]["content_base64"], "aGVsbG8=");
    assert_eq!(down["structuredContent"]["trust"], "untrusted_data");
}

/// A body that never ends and records whether anyone read it.
fn endless_watched() -> (Body, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    let read = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = read.clone();
    let stream = futures_util::stream::repeat_with(move || {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok::<_, std::io::Error>(vec![b'x'; 65536])
    });
    (Body::from_stream(stream), read)
}

fn endless() -> Body {
    endless_watched().0
}

async fn post_raw(l: &Lab, who: Option<&str>, headers: &[(&str, &str)], body: Body) -> StatusCode {
    let mut req = Request::builder()
        .method("POST")
        .uri("/api/v1/engine/messages/blobs");
    if let Some(did) = who {
        req = req.header("authorization", format!("Bearer {}", l.world.token(did)));
    }
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let call = l.world.app.clone().oneshot(req.body(body).unwrap());
    tokio::time::timeout(std::time::Duration::from_secs(5), call)
        .await
        .expect("answered without reading an unbounded body")
        .unwrap()
        .status()
}

#[tokio::test]
async fn uploads_are_refused_before_the_body_is_read() {
    let l = lab().await;
    let (body, read) = endless_watched();
    assert_eq!(
        post_raw(&l, None, &[], body).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(
        !read.load(std::sync::atomic::Ordering::SeqCst),
        "no byte read before auth"
    );
    let declared = (64u64 << 20).to_string();
    let (body, read) = endless_watched();
    assert_eq!(
        post_raw(&l, Some(&l.paul), &[("content-length", &declared)], body).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert!(
        !read.load(std::sync::atomic::Ordering::SeqCst),
        "a declared oversize body is not read"
    );
    assert_eq!(
        post_raw(&l, Some(&l.paul), &[], endless()).await,
        StatusCode::PAYLOAD_TOO_LARGE,
        "an undeclared body is cut off at max_file_bytes"
    );
}

#[tokio::test]
async fn at_most_four_uploads_are_buffered_at_once() {
    let l = lab().await;
    let gate = l.world.mail.upload_gate.clone();
    let held = gate.clone().acquire_many_owned(4).await.unwrap();
    let blocked = tokio::time::timeout(
        std::time::Duration::from_millis(300),
        l.upload(&l.paul, b"waits", "text/plain", &[]),
    )
    .await;
    assert!(blocked.is_err(), "a fifth upload waits for a slot");
    drop(held);
    assert_eq!(
        l.upload(&l.paul, b"waits", "text/plain", &[]).await.status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn a_part_url_on_another_origin_is_never_treated_as_our_file() {
    let l = lab().await;
    let up = json_of(&l.upload(&l.paul, b"mine", "text/plain", &[]).await);
    let id = up["blob_id"].as_str().unwrap();
    let lookalike = format!("https://evil.example/api/v1/engine/messages/blobs/{id}");
    let sent = l
        .world
        .send(
            Who::Token(&l.paul),
            json!({ "to_did": l.ada, "parts": [{ "url": lookalike }] }),
        )
        .await;
    assert_eq!(sent.status, StatusCode::CREATED);
    let read = l
        .world
        .call(
            Who::Token(&l.ada),
            "GET",
            &format!("/messages/{}", sent.body["id"].as_str().unwrap()),
            None,
        )
        .await;
    let part = &read.body["parts"][0];
    assert_eq!(part["url"], lookalike.as_str());
    assert_eq!(part["metadata"]["neutronid.ai/trust"], "external_link");
    assert!(part["metadata"].get("neutronid.ai/blobId").is_none());
    assert_eq!(
        l.download(&l.ada, id).await.status,
        StatusCode::NOT_FOUND,
        "not shared by a look-alike"
    );
}

#[tokio::test]
async fn stalled_uploads_cannot_hold_the_slots() {
    let limits = MailLimits {
        upload_slot_wait: std::time::Duration::from_millis(200),
        upload_read_timeout: std::time::Duration::from_millis(600),
        ..MailLimits::default()
    };
    let l = lab_with(limits).await;
    let mut holders = Vec::new();
    for i in 0..4 {
        holders.push(
            l.world
                .add_agent("usr_a", &format!("stall0000{i:03}"), &format!("Stall {i}"))
                .await,
        );
    }
    let stalled: Vec<_> = holders
        .iter()
        .map(|did| {
            let world = l.world.clone();
            let token = world.token(did);
            tokio::spawn(async move {
                let stream = futures_util::stream::pending::<Result<Vec<u8>, std::io::Error>>();
                let req = Request::builder()
                    .method("POST")
                    .uri("/api/v1/engine/messages/blobs")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from_stream(stream))
                    .unwrap();
                world.app.clone().oneshot(req).await.unwrap().status()
            })
        })
        .collect();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let started = std::time::Instant::now();
    let fifth = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        l.upload(&l.paul, b"fifth", "text/plain", &[]),
    )
    .await
    .expect("the fifth caller is answered while the slots are held");
    assert_eq!(fifth.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(fifth.headers.get("retry-after").is_some());
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "answered promptly"
    );
    for s in stalled {
        assert_eq!(
            s.await.unwrap(),
            StatusCode::BAD_REQUEST,
            "a stalled body times out"
        );
    }
    assert_eq!(
        l.upload(&l.paul, b"after", "text/plain", &[]).await.status,
        StatusCode::CREATED,
        "the slots are free again"
    );
}

#[tokio::test]
async fn one_caller_holds_at_most_one_upload_slot() {
    let l = lab().await;
    let world = l.world.clone();
    let token = world.token(&l.paul);
    let stalled = tokio::spawn(async move {
        let stream = futures_util::stream::pending::<Result<Vec<u8>, std::io::Error>>();
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/engine/messages/blobs")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from_stream(stream))
            .unwrap();
        world.app.clone().oneshot(req).await.unwrap().status()
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let second = l.upload(&l.paul, b"again", "text/plain", &[]).await;
    assert_eq!(second.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(json_of(&second)["error"], "upload_in_progress");
    let other = l.upload(&l.eve, b"mine", "text/plain", &[]).await;
    assert_eq!(
        other.status,
        StatusCode::CREATED,
        "another caller is unaffected"
    );
    stalled.abort();
    let _ = stalled.await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        l.upload(&l.paul, b"again", "text/plain", &[]).await.status,
        StatusCode::CREATED,
        "the slot frees when the upload ends"
    );
}

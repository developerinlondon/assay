//! The files tier against a real S3 store: a MinIO-compatible server in CI
//! (`scripts/files-live-minio.sh`) and iDrive e2 at the release gate
//! (`scripts/files-live-e2.sh`). Every test is `#[ignore]`d and reads
//! `ASSAY_FILES_LIVE_{ENDPOINT,REGION,BUCKET,PREFIX}` plus the key, either
//! as `_ACCESS_KEY_ID`/`_SECRET_ACCESS_KEY` or from `_KEY_FILE` (two lines:
//! id, secret). With `ASSAY_FILES_LIVE_REQUIRE=1` a missing store fails.

mod common;

use std::sync::Arc;
use std::time::Instant;

use assay_mail::files::object_store::{GetOverrides, ObjectStore, StoreErrorKind};
use assay_mail::files::s3::{S3Config, S3Store};
use assay_mail::files::{Backend, FilesConfig, FilesCtx, GIB, MIB, probe, sweep, verify};
use assay_mail::ids::new_ulid;
use assay_sigv4::{Credentials, HeaderRequest, Payload, SigningParams, now_amz_date, sign_headers};
use axum::http::StatusCode;
use common::{Who, World};
use futures_util::StreamExt;
use serde_json::json;
use sha2::{Digest, Sha256};

struct Live {
    cfg: S3Config,
    prefix: String,
    create_bucket: bool,
}

fn live() -> Option<Live> {
    let var = |k: &str| {
        std::env::var(format!("ASSAY_FILES_LIVE_{k}"))
            .ok()
            .filter(|v| !v.is_empty())
    };
    let keys = match var("KEY_FILE") {
        Some(path) => {
            let text = std::fs::read_to_string(path).ok()?;
            let mut lines = text.lines().map(str::trim);
            Some((lines.next()?.to_string(), lines.next()?.to_string()))
        }
        None => Some((var("ACCESS_KEY_ID")?, var("SECRET_ACCESS_KEY")?)),
    };
    let found = (|| {
        let (id, secret) = keys?;
        Some(Live {
            cfg: S3Config {
                endpoint: var("ENDPOINT")?.trim_end_matches('/').to_string(),
                public_endpoint: String::new(),
                region: var("REGION")?,
                bucket: var("BUCKET")?,
                credentials: Credentials::new(id, secret),
            },
            prefix: format!("{}-{}", var("PREFIX")?, new_ulid().to_ascii_lowercase()),
            create_bucket: var("CREATE_BUCKET").as_deref() == Some("1"),
        })
    })();
    if found.is_none() && var("REQUIRE").as_deref() == Some("1") {
        panic!("ASSAY_FILES_LIVE_REQUIRE=1 but the live store is not configured");
    }
    found
}

async fn ensure_bucket(l: &Live) {
    if !l.create_bucket {
        return;
    }
    let url = format!("{}/{}", l.cfg.endpoint, l.cfg.bucket);
    let date = now_amz_date();
    let params = SigningParams::new(&l.cfg.credentials, &l.cfg.region, "s3", &date);
    let signed = sign_headers(
        &params,
        &HeaderRequest {
            method: "PUT",
            url: &url,
            headers: &[],
            payload: Payload::Bytes(&[]),
            content_sha256_header: true,
        },
    )
    .unwrap();
    let mut rb = reqwest::Client::new().put(&signed.url);
    for (k, v) in &signed.headers {
        if k != "host" {
            rb = rb.header(k.as_str(), v.as_str());
        }
    }
    let status = rb.send().await.unwrap().status().as_u16();
    assert!(status == 200 || status == 409, "create bucket: {status}");
}

fn files_cfg(prefix: &str) -> FilesConfig {
    FilesConfig {
        backend: Backend::S3,
        deployment_prefix: prefix.to_string(),
        default_max_file_bytes: GIB,
        default_quota_bytes: 4 * GIB,
        ..FilesConfig::default()
    }
}

async fn put(url: &str, body: Vec<u8>) -> u16 {
    reqwest::Client::new()
        .put(url)
        .body(body)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
#[ignore]
async fn s3_round_trip() {
    let Some(l) = live() else { return };
    ensure_bucket(&l).await;
    let s = S3Store::new(l.cfg.clone()).unwrap();
    let key = format!("{}/o/rt-{}", l.prefix, new_ulid());
    let up = s.create_multipart(&key).await.unwrap();
    let first: Vec<u8> = (0..5 * MIB as usize).map(|i| (i % 251) as u8).collect();
    let url1 = s
        .presign_part(&key, &up, 1, first.len() as u64, 900)
        .unwrap()
        .url;
    assert_eq!(
        put(&url1, first[..first.len() - 1].to_vec()).await,
        403,
        "signed length enforced"
    );
    assert_eq!(put(&url1, first.clone()).await, 200);
    let url2 = s.presign_part(&key, &up, 2, 7, 900).unwrap().url;
    assert_eq!(put(&url2, b"tail!!!".to_vec()).await, 200);
    let parts = s.list_parts(&key, &up).await.unwrap();
    assert_eq!(
        parts.iter().map(|p| (p.number, p.size)).collect::<Vec<_>>(),
        [(1, 5 * MIB as u64), (2, 7)]
    );
    s.complete(&key, &up, &parts).await.unwrap();
    assert_eq!(s.head(&key).await.unwrap().size, 5 * MIB as u64 + 7);
    let mut stream = s.get_stream(&key, 5 * MIB as u64).await.unwrap();
    let mut rest = Vec::new();
    while let Some(c) = stream.next().await {
        rest.extend_from_slice(&c.unwrap());
    }
    assert_eq!(rest, b"tail!!!", "ranged read");
    let o = GetOverrides {
        content_type: "video/mp4".into(),
        content_disposition: "attachment; filename=\"x.mp4\"".into(),
    };
    let get = s.presign_get(&key, 300, Some(&o)).unwrap().url;
    let (status, ctype, disp) = s.probe_get(&get).await.unwrap();
    assert_eq!((status, ctype.as_deref()), (200, Some("video/mp4")));
    assert!(disp.unwrap().starts_with("attachment"));
    assert!(
        s.list_objects(&format!("{}/o/", l.prefix))
            .await
            .unwrap()
            .iter()
            .any(|x| x.key == key)
    );

    let key2 = format!("{}/o/ab-{}", l.prefix, new_ulid());
    let up2 = s.create_multipart(&key2).await.unwrap();
    let exact = s.list_multipart(&key2).await.unwrap();
    assert!(
        exact.iter().any(|u| u.upload_id == up2),
        "listed by its key"
    );
    let by_prefix = s.list_multipart(&format!("{}/o/", l.prefix)).await.unwrap();
    let prefix_listing = by_prefix.iter().any(|u| u.upload_id == up2);
    eprintln!("LIVE list_multipart by prefix finds the upload: {prefix_listing}");
    if std::env::var("ASSAY_FILES_LIVE_PREFIX_LISTING").as_deref() == Ok("1") {
        assert!(
            prefix_listing,
            "the orphan-upload sweep needs prefix listing"
        );
    }
    s.abort(&key2, &up2).await.unwrap();
    let gone = s.list_parts(&key2, &up2).await.unwrap_err();
    assert_eq!(gone.kind, StoreErrorKind::NoSuchUpload);
    s.delete(&key).await.unwrap();
    assert_eq!(
        s.head(&key).await.unwrap_err().kind,
        StoreErrorKind::NotFound
    );
}

#[tokio::test]
#[ignore]
async fn the_probe_passes_and_the_marker_arms() {
    let Some(l) = live() else { return };
    ensure_bucket(&l).await;
    let store = Arc::new(S3Store::new(l.cfg.clone()).unwrap());
    let world = World::with_files(FilesCtx::new(files_cfg(&l.prefix), Some(store.clone()))).await;
    let ctx = &world.mail;
    assert_eq!(probe::run(ctx).await, probe::Probe::Conformant);
    assert!(probe::check_marker(ctx, true).await.unwrap());
    assert!(probe::check_marker(ctx, false).await.unwrap());
    assert_eq!(sweep::orphan_objects(ctx).await.unwrap(), 0);
    let marker = format!("{}/_meta/deployment", l.prefix);
    store.delete(&marker).await.unwrap();
    assert!(
        !probe::check_marker(ctx, false).await.unwrap(),
        "a missing bucket marker opens the breaker"
    );
    for o in store.list_objects(&format!("{}/", l.prefix)).await.unwrap() {
        store.delete(&o.key).await.unwrap();
    }
}

fn part_bytes(n: u32, size: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(size);
    let mut x = 0x9E37_79B9u32.wrapping_mul(n);
    while out.len() < size {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(size);
    out
}

/// A body that sends half its bytes and then fails: a dropped connection.
fn dropped(body: Vec<u8>) -> reqwest::Body {
    let half = body[..body.len() / 2].to_vec();
    let chunks: Vec<Result<Vec<u8>, std::io::Error>> =
        vec![Ok(half), Err(std::io::Error::other("link dropped"))];
    reqwest::Body::wrap_stream(futures_util::stream::iter(chunks))
}

/// 600 MiB from a phone-like client over a lossy link: some part PUTs die
/// mid-body, some are never sent until the client resumes from
/// `GET /uploads/{id}` and `/sign`. The engine verifies the hash from the
/// store, and the download resumes with `Range` after a drop.
#[tokio::test]
#[ignore]
async fn six_hundred_mib_over_a_lossy_link() {
    let Some(l) = live() else { return };
    ensure_bucket(&l).await;
    let started = Instant::now();
    let store = Arc::new(S3Store::new(l.cfg.clone()).unwrap());
    let files = FilesCtx::new(files_cfg(&l.prefix), Some(store.clone()));
    files.set_conformant(true);
    let world = World::with_files(files).await;
    let phone = world.add_agent("usr_a", "paul00000001", "Phone").await;
    let (size, part) = (600 * MIB as usize, 8 * MIB as usize);
    let count = size.div_ceil(part) as u32;
    let len = |n: u32| {
        if n < count {
            part
        } else {
            size - part * (count as usize - 1)
        }
    };
    let mut h = Sha256::new();
    for n in 1..=count {
        h.update(part_bytes(n, len(n)));
    }
    let sha = data_encoding::HEXLOWER.encode(&h.finalize());

    let r = world.call(Who::Token(&phone), "POST", "/uploads",
        Some(json!({ "size": size, "sha256": sha, "media_type": "video/mp4", "filename": "big.mov", "part_size": part }))).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let id = r.body["upload_id"].as_str().unwrap().to_string();
    let client = reqwest::Client::new();
    let (mut dropped_n, mut skipped_n) = (0, 0);
    for p in r.body["parts"].as_array().unwrap() {
        let n = p["n"].as_u64().unwrap() as u32;
        let url = p["url"].as_str().unwrap();
        if n % 9 == 4 {
            skipped_n += 1;
            continue;
        }
        if n % 7 == 3 {
            dropped_n += 1;
            let _ = client
                .put(url)
                .header("content-length", len(n))
                .body(dropped(part_bytes(n, len(n))))
                .send()
                .await;
            continue;
        }
        assert_eq!(put(url, part_bytes(n, len(n))).await, 200, "part {n}");
    }
    let status = world
        .call(Who::Token(&phone), "GET", &format!("/uploads/{id}"), None)
        .await;
    let missing: Vec<u32> = serde_json::from_value(status.body["missing_parts"].clone()).unwrap();
    assert_eq!(
        missing.len(),
        dropped_n + skipped_n,
        "every dropped or skipped part is missing: {missing:?}"
    );
    let signed = world
        .call(
            Who::Token(&phone),
            "POST",
            &format!("/uploads/{id}/sign"),
            Some(json!({ "parts": missing })),
        )
        .await;
    for p in signed.body["parts"].as_array().unwrap() {
        let n = p["n"].as_u64().unwrap() as u32;
        assert_eq!(
            put(p["url"].as_str().unwrap(), part_bytes(n, len(n))).await,
            200,
            "resumed part {n}"
        );
    }
    let uploaded = started.elapsed();
    let done = world
        .call(
            Who::Token(&phone),
            "POST",
            &format!("/uploads/{id}/complete"),
            None,
        )
        .await;
    assert_eq!(done.status, StatusCode::ACCEPTED, "{}", done.body);
    while verify::run_once(&world.mail).await.unwrap() {}
    let verified = started.elapsed();

    let link = world
        .call(
            Who::Token(&phone),
            "GET",
            &format!("/blobs/{id}?redirect=false"),
            None,
        )
        .await;
    assert_eq!(link.status, StatusCode::OK, "{}", link.body);
    let url = link.body["url"].as_str().unwrap().to_string();
    let mut h = Sha256::new();
    let mut got: u64 = 0;
    let mut first = client.get(&url).send().await.unwrap().bytes_stream();
    while let Some(c) = first.next().await {
        let c = c.unwrap();
        h.update(&c);
        got += c.len() as u64;
        if got > 100 * MIB as u64 {
            break;
        }
    }
    drop(first);
    let resumed = client
        .get(&url)
        .header("range", format!("bytes={got}-"))
        .send()
        .await
        .unwrap();
    assert_eq!(resumed.status().as_u16(), 206);
    let mut rest = resumed.bytes_stream();
    while let Some(c) = rest.next().await {
        let c = c.unwrap();
        h.update(&c);
        got += c.len() as u64;
    }
    assert_eq!(got, size as u64);
    assert_eq!(
        data_encoding::HEXLOWER.encode(&h.finalize()),
        sha,
        "downloaded bytes match"
    );
    eprintln!(
        "LOSSY_E2E size={size} parts={count} dropped_mid_body={dropped_n} skipped={skipped_n} upload_s={:.0} verified_s={:.0} total_s={:.0} verify_only_s={:.1}",
        uploaded.as_secs_f64(),
        verified.as_secs_f64(),
        started.elapsed().as_secs_f64(),
        (verified - uploaded).as_secs_f64()
    );
    let del = world
        .call(Who::Token(&phone), "DELETE", &format!("/files/{id}"), None)
        .await;
    assert_eq!(del.status, StatusCode::OK);
    probe::check_marker(&world.mail, true).await.unwrap();
    assert_eq!(sweep::drain_outbox(&world.mail).await.unwrap(), 1);
    store
        .delete(&format!("{}/_meta/deployment", l.prefix))
        .await
        .unwrap();
}

//! Serves a seeded console engine on 127.0.0.1:18951 for the browser check in
//! agentid-docs (`scripts/permissions-e2e.mjs`). Ignored by default: run it with
//! `cargo test -p assay-auth --all-features --test console_e2e_server -- --ignored --nocapture`,
//! wait for READY, and stop it by creating `/tmp/assay-perm-e2e.stop`.

#![cfg(all(
    feature = "backend-sqlite",
    feature = "auth-oidc-provider",
    feature = "auth-zanzibar"
))]

mod common;
#[path = "console/harness.rs"]
mod harness;
#[path = "lifecycle/lab.rs"]
mod lab;

use harness::*;
use lab::{Auth, OWNER};
use serde_json::json;

const STOP_FILE: &str = "/tmp/assay-perm-e2e.stop";

#[tokio::test]
#[ignore = "serves until the stop file appears; used by the browser check"]
async fn serve_seeded_console() {
    let _ = std::fs::remove_file(STOP_FILE);
    let l = console_lab().await;
    let names = [
        ("Storm", "silver"),
        ("Rogue", "silver"),
        ("Kitty", "silver"),
        ("Colossus", "silver"),
        ("Cyclops", "blue"),
        ("Forge", "blue"),
        ("Jean Grey", "blue"),
        ("Wolverine", "gold"),
    ];
    let mut agents = Vec::new();
    for (i, (n, _)) in names.iter().enumerate() {
        agents.push(l.agent(OWNER, n, i as u8 + 1).await);
    }
    for (slug, name) in [
        ("silver", "Silver (lab)"),
        ("blue", "Blue (Grok Bot)"),
        ("gold", "Gold (desktop)"),
    ] {
        l.call(
            "POST",
            "/api/groups",
            Auth::Session(OWNER),
            Some(json!({ "slug": slug, "name": name })),
        )
        .await;
    }
    for (a, (_, team)) in agents.iter().zip(names.iter()) {
        join(&l, Auth::Session(OWNER), team, &agent_subject(&a.did)).await;
    }
    let silver = format!("agentid_group:{OWNER}/silver#member");
    for a in &agents[..4] {
        grant(&l, Auth::Session(OWNER), &agent_subject(&a.did), &silver).await;
    }
    for (i, body) in [
        json!({ "role": "Lead / orchestrator", "catalog_id": "lab-claude", "runs_on": "lab",
                "runtime": "Claude Opus", "tags": ["planning", "repo.write"], "description": "Lead agent." }),
        json!({ "role": "Head agent" }),
    ]
    .into_iter()
    .enumerate()
    {
        l.call(
            "PUT",
            &format!("/api/permissions/agents/{}", agents[3 + i].id),
            Auth::Session(OWNER),
            Some(body),
        )
        .await;
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:18951")
        .await
        .unwrap();
    let app = l.app.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    println!("READY");
    for _ in 0..900 {
        if std::path::Path::new(STOP_FILE).exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

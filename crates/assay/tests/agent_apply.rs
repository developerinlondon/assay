use std::os::unix::fs::PermissionsExt;

use assay::agent_tools::apply::run_with;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const LAB: &str = "agentid_agent:did:web:neutronid.ai:usr_T:slugA";
const ME: &str = "agentid_agent:did:web:neutronid.ai:usr_T:slugB";

fn fake_bao_kv() -> String {
    let dir = std::env::temp_dir().join(format!("assay-apply-bin-{}", rand_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("bao-kv");
    std::fs::write(&script, "#!/bin/sh\necho value\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script.to_string_lossy().into_owned()
}

fn policy_file(engine: &str, grants: Value) -> String {
    let file = std::env::temp_dir().join(format!("assay-apply-policy-{}.json", rand_id()));
    let policy = json!({
        "tenant": "usr_T", "engine": engine, "owner_bao": "x/owner",
        "agents": {"a": "slugA", "b": "slugB"}, "groups": {},
        "grants": grants, "profiles": [], "endpoints": [],
    });
    std::fs::write(&file, policy.to_string()).unwrap();
    file.to_string_lossy().into_owned()
}

fn rand_id() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

async fn engine(existing: Vec<(&str, &str)>, grant_post: u16) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/engine/auth/login"))
        .respond_with(ResponseTemplate::new(200).insert_header("set-cookie", "sid=1; Path=/"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/engine/auth/groups"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"groups": []})))
        .mount(&server)
        .await;
    let grants: Vec<Value> = existing
        .into_iter()
        .map(|(o, s)| json!({"object": o, "relation": "message_send", "subject": s}))
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/v1/engine/auth/grants"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"grants": grants})))
        .mount(&server)
        .await;
    for m in ["POST", "DELETE"] {
        Mock::given(method(m))
            .and(path("/api/v1/engine/auth/grants"))
            .respond_with(ResponseTemplate::new(grant_post))
            .mount(&server)
            .await;
    }
    server
}

async fn writes(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().ends_with("/auth/grants") && r.method.as_str() != "GET")
        .map(|r| format!("{} {}", r.method, String::from_utf8_lossy(&r.body)))
        .collect()
}

#[tokio::test]
async fn converged_dry_run_drift_mass_revoke_and_failure() {
    let bao = fake_bao_kv();
    let rule = json!([{"objects": ["a"], "subjects": ["b"]}]);

    let converged = engine(vec![(LAB, ME)], 201).await;
    let policy = policy_file(&converged.uri(), rule.clone());
    run_with(&policy, false, false, &bao).await.unwrap();
    assert!(
        writes(&converged).await.is_empty(),
        "a converged tenant is left alone"
    );

    let drift = engine(vec![(LAB, ME), ("agentid_agent:other", ME)], 201).await;
    let policy = policy_file(&drift.uri(), rule.clone());
    run_with(&policy, true, false, &bao).await.unwrap();
    assert!(writes(&drift).await.is_empty(), "dry run makes no writes");
    run_with(&policy, false, false, &bao).await.unwrap();
    let seen = writes(&drift).await;
    assert_eq!(seen.len(), 1);
    assert!(seen[0].starts_with("DELETE") && seen[0].contains("agentid_agent:other"));

    let revoke_all = engine(vec![("agentid_agent:other", ME)], 201).await;
    let policy = policy_file(&revoke_all.uri(), rule.clone());
    let err = run_with(&policy, false, false, &bao).await.unwrap_err();
    assert!(err.contains("--allow-mass-revoke"), "{err}");
    assert!(writes(&revoke_all).await.is_empty());

    let half = engine(
        vec![
            ("agentid_agent:o1", ME),
            ("agentid_agent:o2", ME),
            (LAB, ME),
        ],
        201,
    )
    .await;
    let policy = policy_file(&half.uri(), rule.clone());
    let err = run_with(&policy, false, false, &bao).await.unwrap_err();
    assert!(err.contains("--allow-mass-revoke"), "{err}");
    run_with(&policy, false, true, &bao).await.unwrap();
    assert_eq!(writes(&half).await.len(), 2);

    let failing = engine(vec![], 500).await;
    let policy = policy_file(&failing.uri(), rule);
    assert!(run_with(&policy, false, false, &bao).await.is_err());
    assert_eq!(
        writes(&failing).await.len(),
        1,
        "stops at the first failed step"
    );

    let missing = policy_file(&converged.uri(), Value::Null);
    assert!(run_with(&missing, false, false, &bao).await.is_err());
    assert!(writes(&converged).await.is_empty());
}
